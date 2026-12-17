use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use crate::decoder::{FfmpegDecoder, FrameReadAhead};
use crate::export_options::ExportOptions;
use crate::output_file::{create_sibling_temp, publish_without_overwrite};
use crate::probe::VideoInfo;
use crate::progress::ProgressReporter;
use crate::raster::{FontRasterizer, CELL_PIXEL_HEIGHT, CELL_PIXEL_WIDTH};
use crate::render::{self, FrameRenderer, GlyphMode, Quality, ToneCell};
use anyhow::{bail, Context, Result};

const HTML_BUFFER_BYTES: usize = 64 * 1024;
const MAX_HTML_CHUNK_BYTES: usize = 512 * 1024;
const MAX_HTML_CHUNK_FRAMES: usize = 32;
const GLYPH_CELL_WIDTH: usize = 8;
const GLYPH_CELL_HEIGHT: usize = 16;

/// Serializes and writes bounded HTML payload chunks while the caller renders
/// subsequent frames. Chunk buffers are returned for reuse in FIFO order.
struct HtmlChunkWriter<W: Write + Send + 'static> {
    sender: Option<SyncSender<Vec<u8>>>,
    buffers: Option<Receiver<Vec<u8>>>,
    thread: Option<JoinHandle<Result<W>>>,
}

impl<W: Write + Send + 'static> HtmlChunkWriter<W> {
    fn new(writer: W, capacity: usize) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(1);
        let (buffer_sender, buffers) = mpsc::sync_channel(2);
        for _ in 0..2 {
            buffer_sender
                .send(Vec::with_capacity(capacity))
                .map_err(|_| anyhow::anyhow!("could not initialize HTML chunk buffers"))?;
        }
        let thread = thread::Builder::new()
            .name("vid2ascii-html-write".to_owned())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(mut chunk) = receiver.recv() {
                    if let Err(error) = write_frame_chunk(&mut writer, &chunk) {
                        return Err(error);
                    }
                    chunk.clear();
                    if buffer_sender.send(chunk).is_err() {
                        break;
                    }
                }
                Ok(writer)
            })
            .context("could not start HTML chunk writer thread")?;
        Ok(Self {
            sender: Some(sender),
            buffers: Some(buffers),
            thread: Some(thread),
        })
    }

    fn take_buffer(&mut self) -> Result<Vec<u8>> {
        self.buffers
            .as_ref()
            .expect("HTML chunk buffer pool is active")
            .recv()
            .map_err(|_| self.finish_error())
    }

    fn submit(&mut self, chunk: Vec<u8>) -> Result<()> {
        self.sender
            .as_ref()
            .expect("HTML chunk sender is active")
            .send(chunk)
            .map_err(|_| self.finish_error())
    }

    fn finish(self) -> Result<W> {
        self.finish_after_close(|| {})
    }

    fn finish_after_close(mut self, after_close: impl FnOnce()) -> Result<W> {
        self.sender.take();
        after_close();
        self.join()
    }

    fn finish_error(&mut self) -> anyhow::Error {
        self.sender.take();
        self.buffers.take();
        self.join()
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("HTML chunk writer stopped unexpectedly"))
    }

    fn join(&mut self) -> Result<W> {
        self.thread
            .take()
            .expect("HTML chunk writer thread is active")
            .join()
            .map_err(|_| anyhow::anyhow!("HTML chunk writer thread panicked"))?
    }
}

impl<W: Write + Send + 'static> Drop for HtmlChunkWriter<W> {
    fn drop(&mut self) {
        self.sender.take();
        self.buffers.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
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
        width,
        fps,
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
        hwaccel,
        exposure,
        saturation,
        gamma,
        export_cell_aspect,
        resolution: _,
        quality,
        crop,
        dither,
        gif_palette: _,
        glyph_mode,
        braille_threshold,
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
    let (width, height) = crate::playback::dimensions_for_width_with_cell_aspect(
        display_aspect,
        width.unwrap_or(80),
        export_cell_aspect,
    )?;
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
    write_document_start(&mut writer, width, height, fps, glyph_mode)?;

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
    let mut frame_count = 0u64;
    let cell_count = usize::from(width) * usize::from(height);
    let mask_bytes = cell_count.div_ceil(8);
    let frame_bytes = cell_count
        .checked_mul(7)
        .and_then(|bytes| bytes.checked_add(mask_bytes))
        .ok_or_else(|| anyhow::anyhow!("HTML frame payload size overflow"))?;
    // Keep storage bounded while amortizing markup/base64 overhead across a
    // moderate batch of frames. The player decodes only the needed frame.
    let chunk_frames = (MAX_HTML_CHUNK_BYTES / frame_bytes).clamp(1, MAX_HTML_CHUNK_FRAMES);
    let chunk_capacity = chunk_frames.saturating_mul(frame_bytes);
    let mut chunk_writer = HtmlChunkWriter::new(writer, chunk_capacity)?;
    let mut chunk = chunk_writer.take_buffer()?;
    let mut chunk_frame_count = 0usize;
    let channels = if info.has_alpha { 4 } else { 3 };
    let mut cell_buffer = Vec::with_capacity(cell_count);
    let mut cell_pixel_buffer = Vec::with_capacity(cell_count * channels);
    let mut tones = Vec::<ToneCell>::with_capacity(cell_count);
    while let Some((pixels, _decode_time)) = decoder.next_frame()? {
        cell_buffer.clear();
        cell_pixel_buffer.clear();
        tones.clear();
        if glyph_mode == render::GlyphMode::Braille {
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
            tones.extend_from_slice(rasterizer.prepared_tones());
        } else if quality == Quality::Classic
            && dither == render::Dither::None
            && contrast != render::ContrastMode::Adaptive
        {
            cell_buffer.extend_from_slice(renderer.render(
                &pixels,
                info.has_alpha,
                charset,
                invert,
                contrast == render::ContrastMode::Legacy,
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
        if glyph_mode != render::GlyphMode::Braille {
            tones.extend_from_slice(rasterizer.prepare_matched_tones(
                &cell_buffer,
                &cell_pixel_buffer,
                info.has_alpha,
                gray,
            )?);
        }
        rasterizer.apply_temporal_stability_with_gray(
            &pixels,
            sample_width,
            sample_height,
            info.has_alpha,
            gray,
            &mut tones,
        );
        rasterizer.apply_color_grade_to_tones(&mut tones);
        append_frame_payload(&tones, cell_count, &mut chunk);
        chunk_frame_count += 1;
        frame_count += 1;
        if chunk_frame_count == chunk_frames {
            chunk_writer.submit(chunk)?;
            chunk = chunk_writer.take_buffer()?;
            chunk_frame_count = 0;
        }
        progress.inc();
        decoder.recycle(pixels)?;
    }

    if frame_count == 0 {
        bail!("ffmpeg produced no video frames");
    }
    if chunk_frame_count > 0 {
        chunk_writer.submit(chunk)?;
    }
    let mut writer = chunk_writer.finish()?;
    write_document_end(
        &mut writer,
        width,
        height,
        fps,
        frame_count,
        chunk_frames,
        glyph_mode,
    )?;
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

fn write_document_start<W: Write>(
    writer: &mut W,
    width: u16,
    height: u16,
    fps: f64,
    glyph_mode: GlyphMode,
) -> Result<()> {
    let braille = glyph_mode == GlyphMode::Braille;
    let canvas_width = u32::from(width) * GLYPH_CELL_WIDTH as u32;
    let canvas_height = u32::from(height) * GLYPH_CELL_HEIGHT as u32;
    let document = format!(
        r##"<!doctype html>
<html lang="en" data-width="{width}" data-height="{height}" data-fps="{fps:.6}" data-braille="{braille}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>vid2ascii</title>
<style>
:root {{ color-scheme: dark; font-family: system-ui, sans-serif; background: #000; color: #eee; }}
body {{ margin: 0; min-height: 100vh; display: grid; grid-template-rows: 1fr auto; }}
main {{ overflow: auto; display: grid; place-items: center; padding: 1rem; }}
canvas {{ display: block; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); image-rendering: pixelated; }}
nav {{ position: sticky; bottom: 0; display: flex; flex-wrap: wrap; align-items: center; justify-content: center; gap: .6rem; padding: .8rem; background: #171717; }}
button {{ font: inherit; padding: .45rem 1rem; }}
input[type=range] {{ width: min(32rem, 45vw); }}
</style>
</head>
<body>
<main><canvas id="frame" width="{canvas_width}" height="{canvas_height}" aria-label="Animated ASCII video"></canvas></main>
<nav>
  <button id="step-back" type="button" aria-label="Previous frame">Step back</button>
  <button id="toggle" type="button">Pause</button>
  <button id="step-forward" type="button" aria-label="Next frame">Step forward</button>
  <input id="seek" type="range" min="0" max="0" value="0" aria-label="Seek frame">
  <output id="position">0/0</output>
</nav>
"##
    );
    writer.write_all(document.as_bytes())?;
    Ok(())
}

fn append_frame_payload(tones: &[ToneCell], cell_count: usize, output: &mut Vec<u8>) {
    for tone in &tones[..cell_count] {
        output.push(tone.glyph);
    }
    for tone in &tones[..cell_count] {
        output.extend_from_slice(&tone.foreground);
    }
    for tone in &tones[..cell_count] {
        output.extend_from_slice(&tone.background.unwrap_or([0; 3]));
    }
    let mask_start = output.len();
    output.resize(mask_start + cell_count.div_ceil(8), 0);
    for (index, tone) in tones[..cell_count].iter().enumerate() {
        if tone.background.is_some() {
            output[mask_start + index / 8] |= 1 << (index % 8);
        }
    }
}

fn write_frame_chunk<W: Write>(writer: &mut W, bytes: &[u8]) -> Result<()> {
    writer.write_all(b"<script type=\"application/octet-stream\" class=\"frame-chunk\">")?;
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    encode_base64(bytes, &mut encoded);
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"</script>\n")?;
    Ok(())
}

fn encode_base64(bytes: &[u8], output: &mut String) {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for block in bytes.chunks(3) {
        let a = block[0];
        let b = block.get(1).copied().unwrap_or(0);
        let c = block.get(2).copied().unwrap_or(0);
        let encoded = [
            TABLE[usize::from(a >> 2)],
            TABLE[usize::from(((a & 0x03) << 4) | (b >> 4))],
            if block.len() > 1 {
                TABLE[usize::from(((b & 0x0f) << 2) | (c >> 6))]
            } else {
                b'='
            },
            if block.len() > 2 {
                TABLE[usize::from(c & 0x3f)]
            } else {
                b'='
            },
        ];
        for byte in encoded {
            output.push(char::from(byte));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HtmlChunkWriter;
    use std::io::{self, Write};
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use std::sync::{Arc, Mutex};

    struct BlockingTestWriter {
        output: Arc<Mutex<Vec<u8>>>,
        started: SyncSender<()>,
        release: Receiver<()>,
        block_first_write: bool,
    }

    impl Write for BlockingTestWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.block_first_write {
                self.block_first_write = false;
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
            }
            self.output.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn html_finish_drains_the_last_queued_chunk_before_closing_buffer_pool() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let writer = BlockingTestWriter {
            output: Arc::clone(&output),
            started: started_tx,
            release: release_rx,
            block_first_write: true,
        };
        let mut chunks = HtmlChunkWriter::new(writer, 8).unwrap();
        let mut first = chunks.take_buffer().unwrap();
        first.push(1);
        chunks.submit(first).unwrap();
        started_rx.recv().unwrap();
        let mut last = chunks.take_buffer().unwrap();
        last.push(2);
        chunks.submit(last).unwrap();

        // The worker is blocked writing the first chunk while the final chunk
        // is queued. Finish closes input, then unblocks the worker; it must
        // recycle the first buffer and continue through the queued final chunk.
        chunks
            .finish_after_close(|| release_tx.send(()).unwrap())
            .unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let first = output.find("AQ==").unwrap();
        let last = output.find("Ag==").unwrap();
        assert!(first < last);
        assert_eq!(output.matches("class=\"frame-chunk\"").count(), 2);
    }
}

fn write_document_end<W: Write>(
    writer: &mut W,
    width: u16,
    height: u16,
    fps: f64,
    frame_count: u64,
    chunk_frames: usize,
    glyph_mode: GlyphMode,
) -> Result<()> {
    let cell_count = usize::from(width) * usize::from(height);
    let braille = glyph_mode == GlyphMode::Braille;
    writeln!(
        writer,
        "<script type=\"application/json\" id=\"player-config\">{{\"frames\":{frame_count},\"chunkFrames\":{chunk_frames},\"cells\":{cell_count},\"fps\":{fps:.6},\"braille\":{braille}}}</script>"
    )?;
    writer.write_all(
        br###"
<script>
(() => {
  "use strict";
  const config = JSON.parse(document.getElementById("player-config").textContent);
  const width = Number(document.documentElement.dataset.width);
  const height = Number(document.documentElement.dataset.height);
  const chunks = Array.from(document.querySelectorAll(".frame-chunk"));
  const frame = document.getElementById("frame");
  const ctx = frame.getContext("2d", { alpha: false });
  const toggle = document.getElementById("toggle");
  const previous = document.getElementById("step-back");
  const next = document.getElementById("step-forward");
  const seek = document.getElementById("seek");
  const position = document.getElementById("position");
  const frameCount = config.frames;
  const chunkFrames = config.chunkFrames;
  const cells = config.cells;
  const fps = config.fps;
  const frameMs = 1000 / fps;
  const duration = frameCount * frameMs;
  const maskBytes = Math.ceil(cells / 8);
  const frameBytes = cells * 7 + maskBytes;
  const frameImage = ctx.createImageData(frame.width, frame.height);
  const masks = new Map();
  let cachedChunkIndex = -1;
  let cachedChunk = null;
  let playing = true;
  let origin = 0;
  let pausedAt = 0;
  let displayed = -1;

  function glyphMask(glyph) {
    let result = masks.get(glyph);
    if (result) return result;
    const maskCanvas = document.createElement("canvas");
    maskCanvas.width = 8;
    maskCanvas.height = 16;
    const maskContext = maskCanvas.getContext("2d", { willReadFrequently: true });
    maskContext.clearRect(0, 0, 8, 16);
    maskContext.fillStyle = "#fff";
    maskContext.font = "14px ui-monospace, SFMono-Regular, Consolas, monospace";
    maskContext.textBaseline = "top";
    const character = config.braille
      ? String.fromCodePoint(0x2800 + glyph)
      : String.fromCodePoint(glyph);
    maskContext.fillText(character, 0, 0);
    const pixels = maskContext.getImageData(0, 0, 8, 16).data;
    result = new Uint8Array(128);
    for (let i = 0; i < 128; i++) result[i] = pixels[i * 4 + 3];
    masks.set(glyph, result);
    return result;
  }

  function decodeChunk(index) {
    const chunkIndex = Math.floor(index / chunkFrames);
    if (cachedChunkIndex !== chunkIndex) {
      const binary = atob(chunks[chunkIndex].textContent.trim());
      const decoded = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) decoded[i] = binary.charCodeAt(i);
      cachedChunk = decoded;
      cachedChunkIndex = chunkIndex;
    }
    return cachedChunk;
  }

  function show(index) {
    const bytes = decodeChunk(index);
    const frameOffset = (index % chunkFrames) * frameBytes;
    const glyphOffset = frameOffset;
    const foregroundOffset = glyphOffset + cells;
    const backgroundOffset = foregroundOffset + cells * 3;
    const backgroundMaskOffset = backgroundOffset + cells * 3;
    const output = frameImage.data;
    for (let row = 0; row < height; row++) {
      for (let column = 0; column < width; column++) {
        const cell = row * width + column;
        const glyph = bytes[glyphOffset + cell];
        const mask = glyphMask(glyph);
        const foreground = foregroundOffset + cell * 3;
        const background = backgroundOffset + cell * 3;
        const hasBackground = (bytes[backgroundMaskOffset + (cell >> 3)] & (1 << (cell & 7))) !== 0;
        const fr = bytes[foreground];
        const fg = bytes[foreground + 1];
        const fb = bytes[foreground + 2];
        const br = hasBackground ? bytes[background] : 0;
        const bg = hasBackground ? bytes[background + 1] : 0;
        const bb = hasBackground ? bytes[background + 2] : 0;
        for (let y = 0; y < 16; y++) {
          let outputOffset = ((row * 16 + y) * frame.width + column * 8) * 4;
          const maskOffset = y * 8;
          for (let x = 0; x < 8; x++) {
            const alpha = mask[maskOffset + x];
            const inverse = 255 - alpha;
            output[outputOffset++] = Math.round((fr * alpha + br * inverse) / 255);
            output[outputOffset++] = Math.round((fg * alpha + bg * inverse) / 255);
            output[outputOffset++] = Math.round((fb * alpha + bb * inverse) / 255);
            output[outputOffset++] = 255;
          }
        }
      }
    }
    ctx.putImageData(frameImage, 0, 0);
    displayed = index;
    seek.value = String(index);
    position.textContent = `${index + 1}/${frameCount}`;
  }

  function tick(now) {
    if (playing && frameCount > 0) {
      const elapsed = Math.max(0, now - origin) % duration;
      const index = Math.floor(elapsed / frameMs);
      if (index !== displayed) {
        show(index);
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

  function pauseAt(index) {
    playing = false;
    pausedAt = index * frameMs;
    origin = performance.now() - pausedAt;
    toggle.textContent = "Play";
    show(index);
  }

  seek.max = String(Math.max(0, frameCount - 1));
  seek.addEventListener("input", () => pauseAt(Number(seek.value)));
  previous.addEventListener("click", () => pauseAt((displayed - 1 + frameCount) % frameCount));
  next.addEventListener("click", () => pauseAt((displayed + 1) % frameCount));
  if (frameCount > 0) {
    show(0);
    origin = performance.now();
  }
  requestAnimationFrame(tick);
})();
</script>
</body>
</html>
"###,
    )?;
    Ok(())
}
