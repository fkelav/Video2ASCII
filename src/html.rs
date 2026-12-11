use std::fmt::Write as FmtWrite;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::decoder::FfmpegDecoder;
use crate::export_options::ExportOptions;
use crate::output_file::{create_sibling_temp, publish_without_overwrite};
use crate::playback::dimensions_for_width;
use crate::probe::VideoInfo;
use crate::progress::ProgressReporter;
use crate::raster::{FontRasterizer, CELL_PIXEL_HEIGHT, CELL_PIXEL_WIDTH};
use crate::render::{self, FrameRenderer, Quality, ToneCell};
use anyhow::{bail, Context, Result};

const HTML_BUFFER_BYTES: usize = 64 * 1024;

pub fn export(
    input: &Path,
    output: &Path,
    info: &VideoInfo,
    options: ExportOptions<'_>,
) -> Result<()> {
    let ExportOptions {
        width,
        fps,
        charset,
        invert,
        gray,
        contrast,
        color_fit,
        resolution: _,
        quality,
        crop,
        dither,
        gif_palette: _,
        glyph_mode,
        ..
    } = options;
    require_html_extension(output)?;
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
    let (width, height) = dimensions_for_width(display_aspect, width.unwrap_or(80))?;
    let expected_frames = info
        .duration_seconds
        .map(|duration| (duration * fps).round().clamp(1.0, u64::MAX as f64) as u64)
        .or(info.frame_count);
    let duration_text = info
        .duration_seconds
        .map(|seconds| format!(", {seconds:.2}s"))
        .unwrap_or_default();
    let progress = ProgressReporter::new(
        expected_frames,
        format!("{width}x{height} at {fps:.3} fps{duration_text}"),
    )?;

    let temp = create_sibling_temp(output)?;
    let mut writer = BufWriter::with_capacity(HTML_BUFFER_BYTES, temp);
    write_document_start(&mut writer, width, height, fps)?;

    let (subcell_x, subcell_y) = if glyph_mode == render::GlyphMode::Braille {
        (2, 4)
    } else {
        quality.sample_factor()
    };
    let sample_width = width
        .checked_mul(subcell_x as u16)
        .ok_or_else(|| anyhow::anyhow!("subcell decode width overflow"))?;
    let sample_height = height
        .checked_mul(subcell_y as u16)
        .ok_or_else(|| anyhow::anyhow!("subcell decode height overflow"))?;
    let mut decoder =
        FfmpegDecoder::new(input, info, sample_width, sample_height, Some(fps), crop)?;
    let mut renderer = FrameRenderer::default();
    let mut rasterizer = FontRasterizer::new(
        width,
        height,
        charset,
        CELL_PIXEL_WIDTH,
        CELL_PIXEL_HEIGHT,
        quality,
        (0, 0, CELL_PIXEL_WIDTH, CELL_PIXEL_HEIGHT),
        color_fit,
    )?;
    let mut frame_count = 0u64;
    let mut colors = String::new();
    let mut backgrounds = String::new();
    let cell_count = usize::from(width) * usize::from(height);
    let channels = if info.has_alpha { 4 } else { 3 };
    let mut cell_buffer = Vec::with_capacity(cell_count);
    let mut cell_pixel_buffer = Vec::with_capacity(cell_count * channels);
    let mut tones = Vec::<ToneCell>::with_capacity(cell_count);
    let mut first = true;

    while let Some(pixels) = decoder.next_frame()? {
        cell_buffer.clear();
        cell_pixel_buffer.clear();
        tones.clear();
        if glyph_mode == render::GlyphMode::Braille {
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
            tones.extend_from_slice(rasterizer.prepared_tones());
        } else if quality == Quality::Classic
            && dither == render::Dither::None
            && contrast != render::ContrastMode::Adaptive
        {
            cell_buffer.extend_from_slice(renderer.render(
                pixels,
                info.has_alpha,
                charset,
                invert,
                contrast == render::ContrastMode::Legacy,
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
        if glyph_mode != render::GlyphMode::Braille {
            tones.extend_from_slice(rasterizer.prepare_matched_tones(
                &cell_buffer,
                &cell_pixel_buffer,
                info.has_alpha,
                gray,
            )?);
        }
        append_colors(&tones, &mut colors, &mut backgrounds);
        if !first {
            writer.write_all(b",\n")?;
        }
        write_frame_json(&mut writer, &tones, &colors, &backgrounds)?;
        first = false;
        frame_count += 1;
        progress.inc();
    }

    if frame_count == 0 {
        bail!("ffmpeg produced no video frames");
    }
    write_document_end(&mut writer)?;
    writer.flush().context("could not flush HTML output")?;
    let temp = writer
        .into_inner()
        .map_err(|error| error.into_error())
        .context("could not finish buffered HTML output")?;
    temp.as_file()
        .sync_all()
        .context("could not sync temporary HTML output")?;
    publish_without_overwrite(temp, output)?;
    progress.finish(format!("Wrote {frame_count} frames"));
    Ok(())
}

fn require_html_extension(output: &Path) -> Result<()> {
    match output.extension().and_then(|extension| extension.to_str()) {
        Some(extension)
            if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") =>
        {
            Ok(())
        }
        _ => bail!("HTML export needs an .html or .htm output extension"),
    }
}

fn write_document_start<W: Write>(writer: &mut W, width: u16, height: u16, fps: f64) -> Result<()> {
    write!(
        writer,
        r##"<!doctype html>
<html lang="en" data-width="{width}" data-height="{height}" data-fps="{fps:.6}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>vid2ascii</title>
<style>
:root {{ color-scheme: dark; font-family: system-ui, sans-serif; background: #000; color: #eee; }}
body {{ margin: 0; min-height: 100vh; display: grid; grid-template-rows: 1fr auto; }}
main {{ overflow: auto; display: grid; place-items: center; padding: 1rem; }}
pre {{ margin: 0; color: #fff; background: #000; font: 12px/2ch ui-monospace, SFMono-Regular, Consolas, monospace; white-space: pre; }}
nav {{ position: sticky; bottom: 0; display: flex; justify-content: center; padding: .8rem; background: #171717; }}
button {{ font: inherit; padding: .45rem 1rem; }}
</style>
</head>
<body>
<main><pre id="frame" aria-label="Animated ASCII video"></pre></main>
<nav><button id="toggle" type="button">Pause</button></nav>
<script type="application/json" id="frame-data">[
"##
    )?;
    Ok(())
}

fn append_colors(tones: &[ToneCell], colors: &mut String, backgrounds: &mut String) {
    colors.clear();
    backgrounds.clear();
    colors.reserve(tones.len() * 6);
    backgrounds.reserve(tones.len() * 6);
    for tone in tones {
        let [red, green, blue] = tone.foreground;
        let _ = write!(colors, "{red:02x}{green:02x}{blue:02x}");
        let bg = tone.background.unwrap_or([0; 3]);
        let _ = write!(backgrounds, "{:02x}{:02x}{:02x}", bg[0], bg[1], bg[2]);
    }
}

fn write_frame_json<W: Write>(
    writer: &mut W,
    tones: &[ToneCell],
    colors: &str,
    backgrounds: &str,
) -> Result<()> {
    let chars = tones
        .iter()
        .map(|tone| tone.glyph_text())
        .collect::<String>();
    writer.write_all(b"{\"chars\":")?;
    write_safe_json_string(writer, &chars)?;
    writer.write_all(b",\"colors\":")?;
    write_safe_json_string(writer, colors)?;
    writer.write_all(b",\"backgrounds\":")?;
    write_safe_json_string(writer, backgrounds)?;
    writer.write_all(b"}")?;
    Ok(())
}

fn write_safe_json_string<W: Write>(writer: &mut W, value: &str) -> Result<()> {
    let encoded = serde_json::to_string(value).context("could not encode an HTML frame")?;
    let bytes = encoded.as_bytes();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        let replacement: Option<&[u8]> = match byte {
            b'<' => Some(b"\\u003c"),
            b'>' => Some(b"\\u003e"),
            b'&' => Some(b"\\u0026"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            writer.write_all(&bytes[start..index])?;
            writer.write_all(replacement)?;
            start = index + 1;
        }
    }
    writer.write_all(&bytes[start..])?;
    Ok(())
}

fn write_document_end<W: Write>(writer: &mut W) -> Result<()> {
    writer.write_all(
        br###"
]</script>
<script>
(() => {
  "use strict";
  const frames = JSON.parse(document.getElementById("frame-data").textContent);
  const width = Number(document.documentElement.dataset.width);
  const fps = Number(document.documentElement.dataset.fps);
  const frame = document.getElementById("frame");
  const toggle = document.getElementById("toggle");
  const frameMs = 1000 / fps;
  const duration = frames.length * frameMs;
  let playing = true;
  let origin = performance.now();
  let pausedAt = 0;
  let displayed = -1;

  function show(index) {
    const item = frames[index];
    const fragment = document.createDocumentFragment();
    let runColor = "";
  let runBackground = "";
    let runText = "";
    function flush() {
      if (!runText) return;
      const span = document.createElement("span");
      span.style.color = "#" + runColor;
      span.style.backgroundColor = "#" + runBackground;
      span.textContent = runText;
      fragment.appendChild(span);
      runText = "";
    }
    for (let i = 0; i < item.chars.length; i++) {
      if (i > 0 && i % width === 0) {
        flush();
        fragment.appendChild(document.createTextNode("\n"));
      }
      const color = item.colors.slice(i * 6, i * 6 + 6);
      const background = item.backgrounds.slice(i * 6, i * 6 + 6);
      if (color !== runColor || background !== runBackground) {
        flush();
        runColor = color;
        runBackground = background;
      }
      runText += item.chars[i];
    }
    flush();
    frame.replaceChildren(fragment);
  }

  function tick(now) {
    if (playing && frames.length > 0) {
      const elapsed = Math.max(0, now - origin) % duration;
      const index = Math.floor(elapsed / frameMs);
      if (index !== displayed) {
        show(index);
        displayed = index;
      }
    }
    requestAnimationFrame(tick);
  }

  toggle.addEventListener("click", () => {
    if (playing) {
      pausedAt = performance.now() - origin;
      playing = false;
      toggle.textContent = "Play";
    } else {
      origin = performance.now() - pausedAt;
      playing = true;
      toggle.textContent = "Pause";
    }
  });

  if (frames.length > 0) show(0);
  requestAnimationFrame(tick);
})();
</script>
</body>
</html>
"###,
    )?;
    Ok(())
}
