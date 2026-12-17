use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};

use crate::decoder::{FfmpegDecoder, FfmpegStopHandle};
use crate::probe::VideoInfo;
use crate::raster::{FontRasterizer, CELL_PIXEL_HEIGHT, CELL_PIXEL_WIDTH};
use crate::render::{
    self, ColorFit, ColorStyle, ContrastMode, FrameRenderer, GlyphMode, Quality, ToneCell,
};

const MAX_CELLS: usize = 1_000_000;
const CHAR_WIDTH_TO_HEIGHT: f64 = 0.5;

pub struct PlaybackOptions<'a> {
    pub requested_width: Option<u16>,
    pub fps: f64,
    pub charset: &'a [u8],
    pub invert: bool,
    pub color: bool,
    pub gray: bool,
    pub cell_aspect: f64,
    pub crop: Option<crate::geometry::CropRect>,
    pub quality: Quality,
    pub glyph_mode: GlyphMode,
    pub braille_threshold: render::BrailleThreshold,
    pub dither: render::Dither,
    pub contrast: ContrastMode,
    pub color_fit: ColorFit,
    pub color_reconstruction: render::ColorReconstruction,
    pub ascii_readability: f32,
    pub color_style: ColorStyle,
    pub glyph_search: render::GlyphSearch,
    pub glyph_fit: render::GlyphFit,
    pub raster_paint: render::RasterPaint,
    pub reuse_static: bool,
    pub temporal_stability: bool,
    pub scaler: crate::export_options::Scaler,
    pub hwaccel: crate::export_options::HwAccel,
    pub exposure: f32,
    pub saturation: f32,
    pub gamma: f32,
}

pub fn play(input: &Path, info: &VideoInfo, options: PlaybackOptions<'_>) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("terminal playback requires stdout to be an interactive terminal");
    }
    let (terminal_width, terminal_height) =
        terminal::size().context("cannot read terminal size")?;
    if terminal_width == 0 || terminal_height == 0 {
        bail!("terminal has no usable display area");
    }
    let (width, height) = fit_dimensions(
        options
            .crop
            .map(|crop| {
                crop.display_aspect(
                    info.display_aspect,
                    (info.raw_oriented_width, info.raw_oriented_height),
                )
            })
            .unwrap_or(info.display_aspect),
        options.requested_width,
        terminal_width,
        terminal_height,
        options.cell_aspect,
    )?;

    eprintln!(
        "Playing {}x{} video at {:.3} fps. Press q or Ctrl-C to stop; Space or p pauses.",
        info.width, info.height, options.fps
    );
    let (subcell_x, subcell_y) = if options.glyph_mode == GlyphMode::Braille {
        (2, 4)
    } else {
        let (x, y) = options.quality.sample_factor();
        (x as u16, y as u16)
    };
    let sample_width = width
        .checked_mul(subcell_x)
        .ok_or_else(|| anyhow::anyhow!("subcell decode width overflow"))?;
    let sample_height = height
        .checked_mul(subcell_y)
        .ok_or_else(|| anyhow::anyhow!("subcell decode height overflow"))?;
    let terminal_guard = TerminalGuard::enter()?;
    let mut ui = PlaybackUi::new(
        terminal_guard,
        width,
        height,
        options.color || options.gray,
        (terminal_width, terminal_height),
    );
    let mut worker = PreparedWorker::start(
        input,
        info,
        width,
        height,
        sample_width,
        sample_height,
        &options,
    )?;
    let frame_period = Duration::from_secs_f64(1.0 / options.fps);
    let mut submitted = 0u64;
    let mut dropped = 0u64;
    let mut prepared_render_times = DurationHistogram::default();
    let mut first_decode_micros = 0u64;
    let mut first_render_micros = 0u64;
    let mut quit = false;

    'playback: loop {
        let frame = loop {
            if !ui.poll()? {
                quit = true;
                break 'playback;
            }
            match worker.recv_timeout(Duration::from_millis(20)) {
                Ok(PrepareMessage::Frame(frame)) => break frame,
                Ok(PrepareMessage::Error(error)) => return Err(error),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    worker.finish()?;
                    break 'playback;
                }
            }
        };
        prepared_render_times.observe(frame.render_time);
        if frame.index == 0 {
            first_decode_micros = frame.decode_time.as_micros().min(u128::from(u64::MAX)) as u64;
            first_render_micros = frame.render_time.as_micros().min(u128::from(u64::MAX)) as u64;
        }

        loop {
            if !ui.poll()? {
                worker.recycle(frame.tones);
                quit = true;
                break 'playback;
            }
            if ui.clock.is_paused() || ui.screen_suspended {
                if !ui.wait_and_poll(Duration::from_millis(20))? {
                    worker.recycle(frame.tones);
                    quit = true;
                    break 'playback;
                }
                continue;
            }
            ui.clock.start_if_needed(Instant::now());
            let deadline = ui.clock.deadline(frame.index, frame_period);
            let now = Instant::now();
            if deadline.is_some_and(|deadline| is_late(now, deadline, frame_period)) {
                dropped += 1;
                worker.recycle(frame.tones);
                break;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                ui.present(&frame.tones)?;
                submitted += 1;
                worker.recycle(frame.tones);
                break;
            }
            let until_deadline = deadline
                .map(|deadline| deadline.saturating_duration_since(now))
                .unwrap_or(Duration::ZERO)
                .min(Duration::from_millis(20));
            if !ui.wait_and_poll(until_deadline)? {
                worker.recycle(frame.tones);
                quit = true;
                break 'playback;
            }
        }
    }

    if quit {
        worker.cancel_and_join();
    } else {
        worker.finish()?;
    }
    let playback_elapsed = ui.clock.active_elapsed(Instant::now()).as_secs_f64();
    let bytes_written = ui.bytes_written;
    let p95 = prepared_render_times.p95_milliseconds();
    drop(ui);
    eprintln!(
        "playback requested_fps={:.3} effective_fps={:.3} submitted={submitted} dropped={dropped} bytes={bytes_written} first_decode_ms={:.3} first_render_ms={:.3} prepared_p95_ms={p95:.3}",
        options.fps,
        submitted as f64 / playback_elapsed.max(f64::MIN_POSITIVE),
        first_decode_micros as f64 / 1000.0,
        first_render_micros as f64 / 1000.0,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn render_frame(
    pixels: &[u8],
    alpha: bool,
    sample_width: u16,
    sample_height: u16,
    charset: &[u8],
    invert: bool,
    gray: bool,
    quality: Quality,
    glyph_mode: GlyphMode,
    dither: render::Dither,
    contrast: ContrastMode,
    renderer: &mut FrameRenderer,
    tone_rasterizer: &mut FontRasterizer,
    cell_buffer: &mut Vec<u8>,
    cell_pixel_buffer: &mut Vec<u8>,
    tones: &mut Vec<ToneCell>,
) -> Result<()> {
    tones.clear();
    if glyph_mode == GlyphMode::Braille {
        tones.extend_from_slice(tone_rasterizer.match_braille(
            pixels,
            sample_width,
            sample_height,
            alpha,
            gray,
            invert,
            contrast,
            dither,
        )?);
    } else if quality == Quality::Classic
        && dither == render::Dither::None
        && contrast != ContrastMode::Adaptive
    {
        let cells = renderer.render(
            pixels,
            alpha,
            charset,
            invert,
            contrast == ContrastMode::Legacy,
        );
        render::source_tone_cells(cells, pixels, alpha, gray, tones);
        tone_rasterizer.apply_color_style_to_tones(tones);
    } else {
        cell_buffer.clear();
        cell_pixel_buffer.clear();
        let (cells, colors) = tone_rasterizer.match_subcells(
            pixels,
            sample_width,
            sample_height,
            alpha,
            charset,
            gray,
            invert,
            contrast,
            dither,
        )?;
        cell_buffer.extend_from_slice(cells);
        cell_pixel_buffer.extend_from_slice(colors);
        tones.extend_from_slice(tone_rasterizer.prepare_matched_tones(
            cell_buffer,
            cell_pixel_buffer,
            alpha,
            gray,
        )?);
    }
    tone_rasterizer.apply_temporal_stability_with_gray(
        pixels,
        sample_width,
        sample_height,
        alpha,
        gray,
        tones,
    );
    tone_rasterizer.apply_color_grade_to_tones(tones);
    Ok(())
}

const PREPARED_QUEUE_SIZE: usize = 2;
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(20);

struct PreparedFrame {
    index: u64,
    tones: Vec<ToneCell>,
    decode_time: Duration,
    render_time: Duration,
}

enum PrepareMessage {
    Frame(PreparedFrame),
    Error(anyhow::Error),
}

struct PreparedWorker {
    receiver: Option<Receiver<PrepareMessage>>,
    recycled: Option<SyncSender<Vec<ToneCell>>>,
    cancelled: Arc<AtomicBool>,
    stop_handle: FfmpegStopHandle,
    thread: Option<JoinHandle<()>>,
    finished: bool,
}

impl PreparedWorker {
    #[allow(clippy::too_many_arguments)]
    fn start(
        input: &Path,
        info: &VideoInfo,
        width: u16,
        height: u16,
        sample_width: u16,
        sample_height: u16,
        options: &PlaybackOptions<'_>,
    ) -> Result<Self> {
        let decoder = FfmpegDecoder::new(
            input,
            info,
            sample_width,
            sample_height,
            Some(options.fps),
            options.crop,
            options.scaler,
            options.hwaccel,
        )?;
        let stop_handle = decoder.stop_handle();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let charset = options.charset.to_vec();
        let alpha = info.has_alpha;
        let invert = options.invert;
        let gray = options.gray;
        let quality = options.quality;
        let glyph_mode = options.glyph_mode;
        let braille_threshold = options.braille_threshold;
        let dither = options.dither;
        let contrast = options.contrast;
        let color_fit = options.color_fit;
        let color_style = options.color_style;
        let glyph_search = options.glyph_search;
        let glyph_fit = options.glyph_fit;
        let color_reconstruction = options.color_reconstruction;
        let ascii_readability = options.ascii_readability;
        let raster_paint = options.raster_paint;
        let reuse_static = options.reuse_static;
        let temporal_stability = options.temporal_stability;
        let exposure = options.exposure;
        let saturation = options.saturation;
        let gamma = options.gamma;
        let frame_rate = options.fps;
        let color_transfer = info.render_color_transfer();
        let color_primaries = info.render_color_primaries();
        let cell_count = usize::from(width) * usize::from(height);
        let (frame_sender, receiver) = mpsc::sync_channel(PREPARED_QUEUE_SIZE);
        let (recycle_sender, recycle_receiver) = mpsc::sync_channel(PREPARED_QUEUE_SIZE + 1);
        for _ in 0..PREPARED_QUEUE_SIZE {
            recycle_sender
                .send(Vec::with_capacity(cell_count))
                .expect("recycle receiver is active");
        }

        let thread = thread::Builder::new()
            .name("vid2ascii-prepare".to_owned())
            .spawn(move || {
                let mut decoder = decoder;
                let mut rasterizer = match FontRasterizer::new(
                    width,
                    height,
                    &charset,
                    CELL_PIXEL_WIDTH,
                    CELL_PIXEL_HEIGHT,
                    quality,
                    (0, 0, CELL_PIXEL_WIDTH, CELL_PIXEL_HEIGHT),
                    color_fit,
                ) {
                    Ok(rasterizer) => rasterizer,
                    Err(error) => {
                        let _ = frame_sender.send(PrepareMessage::Error(error));
                        return;
                    }
                };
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
                    color_transfer,
                    color_primaries,
                );
                rasterizer.set_frame_rate(frame_rate);
                let mut renderer = FrameRenderer::default();
                let channels = if alpha { 4 } else { 3 };
                let mut cell_buffer = Vec::with_capacity(cell_count);
                let mut cell_pixel_buffer = Vec::with_capacity(cell_count * channels);
                let mut tones = Vec::with_capacity(cell_count);
                let mut index = 0u64;

                loop {
                    if worker_cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    let decode_start = Instant::now();
                    let pixels = match decoder.next_frame() {
                        Ok(Some(pixels)) => pixels,
                        Ok(None) => return,
                        Err(error) => {
                            if !worker_cancelled.load(Ordering::Acquire) {
                                let _ = frame_sender.send(PrepareMessage::Error(error));
                            }
                            return;
                        }
                    };
                    let decode_time = decode_start.elapsed();
                    let render_start = Instant::now();
                    if let Err(error) = render_frame(
                        pixels,
                        alpha,
                        sample_width,
                        sample_height,
                        &charset,
                        invert,
                        gray,
                        quality,
                        glyph_mode,
                        dither,
                        contrast,
                        &mut renderer,
                        &mut rasterizer,
                        &mut cell_buffer,
                        &mut cell_pixel_buffer,
                        &mut tones,
                    ) {
                        if !worker_cancelled.load(Ordering::Acquire) {
                            let _ = frame_sender.send(PrepareMessage::Error(error));
                        }
                        return;
                    }
                    let render_time = render_start.elapsed();
                    let frame_tones = std::mem::take(&mut tones);
                    if frame_sender
                        .send(PrepareMessage::Frame(PreparedFrame {
                            index,
                            tones: frame_tones,
                            decode_time,
                            render_time,
                        }))
                        .is_err()
                    {
                        return;
                    }
                    index = index.saturating_add(1);

                    loop {
                        if worker_cancelled.load(Ordering::Acquire) {
                            return;
                        }
                        match recycle_receiver.recv_timeout(INPUT_POLL_INTERVAL) {
                            Ok(recycled) => {
                                tones = recycled;
                                break;
                            }
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                }
            })
            .context("could not start video preparation thread")?;

        Ok(Self {
            receiver: Some(receiver),
            recycled: Some(recycle_sender),
            cancelled,
            stop_handle,
            thread: Some(thread),
            finished: false,
        })
    }

    fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<PrepareMessage, RecvTimeoutError> {
        self.receiver
            .as_ref()
            .expect("frame receiver is active")
            .recv_timeout(timeout)
    }

    fn recycle(&self, tones: Vec<ToneCell>) {
        if let Some(recycled) = &self.recycled {
            let _ = recycled.try_send(tones);
        }
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("video preparation thread panicked"))?;
        }
        self.finished = true;
        Ok(())
    }

    fn cancel_and_join(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.receiver.take();
        self.recycled.take();
        self.stop_handle.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.finished = true;
    }
}

impl Drop for PreparedWorker {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel_and_join();
        }
    }
}

struct PlaybackUi {
    terminal: TerminalGuard,
    width: u16,
    height: u16,
    color: bool,
    terminal_size: (u16, u16),
    screen_suspended: bool,
    clock: PlaybackClock,
    previous_tones: Vec<ToneCell>,
    frame_output: Vec<u8>,
    full_output: Vec<u8>,
    bytes_written: u64,
}

impl PlaybackUi {
    fn new(
        terminal: TerminalGuard,
        width: u16,
        height: u16,
        color: bool,
        terminal_size: (u16, u16),
    ) -> Self {
        let output_capacity = usize::from(width) * usize::from(height) * 32;
        Self {
            terminal,
            width,
            height,
            color,
            terminal_size,
            screen_suspended: false,
            clock: PlaybackClock::default(),
            previous_tones: Vec::with_capacity(usize::from(width) * usize::from(height)),
            frame_output: Vec::with_capacity(output_capacity),
            full_output: Vec::with_capacity(output_capacity),
            bytes_written: 0,
        }
    }

    fn poll(&mut self) -> Result<bool> {
        while event::poll(Duration::ZERO).context("terminal input error")? {
            if !self.handle_event(event::read().context("terminal input error")?)? {
                return Ok(false);
            }
        }
        self.refresh_terminal_size()?;
        Ok(true)
    }

    fn wait_and_poll(&mut self, wait: Duration) -> Result<bool> {
        let mut keep_playing = true;
        if event::poll(wait).context("terminal input error")? {
            keep_playing = self.handle_event(event::read().context("terminal input error")?)?;
        }
        self.refresh_terminal_size()?;
        Ok(keep_playing)
    }

    fn handle_event(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::Key(key) if is_quit_key(key) => return Ok(false),
            Event::Key(key) if is_pause_key(key) => self.clock.toggle_user_pause(Instant::now()),
            Event::Resize(width, height) => self.refresh_size((width, height))?,
            _ => {}
        }
        Ok(true)
    }

    fn refresh_terminal_size(&mut self) -> Result<()> {
        let size = terminal::size().context("cannot read terminal size")?;
        self.refresh_size(size)
    }

    fn refresh_size(&mut self, size: (u16, u16)) -> Result<()> {
        if size == self.terminal_size {
            return Ok(());
        }
        self.terminal_size = size;
        let undersized = size.0 < self.width || size.1 < self.height;
        self.clock.set_size_pause(undersized, Instant::now());
        self.screen_suspended = undersized;
        execute!(self.terminal.stdout, Clear(ClearType::All), MoveTo(0, 0))
            .context("could not clear resized terminal")?;
        if undersized {
            let message = format!("Paused; resize to at least {}x{}", self.width, self.height);
            let length = message.len().min(usize::from(size.0));
            Self::write_output(
                &mut self.terminal,
                &mut self.bytes_written,
                &message.as_bytes()[..length],
            )?;
        } else if !self.previous_tones.is_empty() {
            self.redraw_previous()?;
        } else {
            self.terminal
                .stdout
                .flush()
                .context("could not flush resized terminal")?;
        }
        Ok(())
    }

    fn present(&mut self, tones: &[ToneCell]) -> Result<()> {
        if self.screen_suspended {
            return Ok(());
        }
        render::append_terminal_diff_tones(
            &self.previous_tones,
            tones,
            self.width,
            self.height,
            self.color,
            &mut self.frame_output,
            &mut self.full_output,
        );
        Self::write_output(
            &mut self.terminal,
            &mut self.bytes_written,
            &self.frame_output,
        )?;
        self.previous_tones.clear();
        self.previous_tones.extend_from_slice(tones);
        Ok(())
    }

    fn redraw_previous(&mut self) -> Result<()> {
        render::append_terminal_diff_tones(
            &[],
            &self.previous_tones,
            self.width,
            self.height,
            self.color,
            &mut self.frame_output,
            &mut self.full_output,
        );
        Self::write_output(
            &mut self.terminal,
            &mut self.bytes_written,
            &self.frame_output,
        )
    }

    fn write_output(
        terminal: &mut TerminalGuard,
        bytes_written: &mut u64,
        output: &[u8],
    ) -> Result<()> {
        terminal
            .stdout
            .write_all(output)
            .and_then(|_| terminal.stdout.flush())
            .context("could not write terminal frame")?;
        *bytes_written = bytes_written.saturating_add(output.len() as u64);
        Ok(())
    }
}

#[derive(Default)]
struct PlaybackClock {
    timeline_start: Option<Instant>,
    user_paused: bool,
    size_paused: bool,
    paused_since: Option<Instant>,
}

impl PlaybackClock {
    fn is_paused(&self) -> bool {
        self.user_paused || self.size_paused
    }

    fn set_user_pause(&mut self, paused: bool, now: Instant) {
        let was_paused = self.is_paused();
        self.user_paused = paused;
        self.adjust_pause(was_paused, now);
    }

    fn toggle_user_pause(&mut self, now: Instant) {
        self.set_user_pause(!self.user_paused, now);
    }

    fn set_size_pause(&mut self, paused: bool, now: Instant) {
        let was_paused = self.is_paused();
        self.size_paused = paused;
        self.adjust_pause(was_paused, now);
    }

    fn adjust_pause(&mut self, was_paused: bool, now: Instant) {
        let is_paused = self.is_paused();
        match (was_paused, is_paused) {
            (false, true) => self.paused_since = Some(now),
            (true, false) => {
                if let (Some(start), Some(paused_since)) = (self.timeline_start, self.paused_since)
                {
                    self.timeline_start =
                        start.checked_add(now.saturating_duration_since(paused_since));
                }
                self.paused_since = None;
            }
            _ => {}
        }
    }

    fn start_if_needed(&mut self, now: Instant) {
        self.timeline_start.get_or_insert(now);
    }

    fn deadline(&self, index: u64, period: Duration) -> Option<Instant> {
        self.timeline_start
            .map(|start| start + period.saturating_mul(index.min(u32::MAX as u64) as u32))
    }

    fn active_elapsed(&self, now: Instant) -> Duration {
        let Some(start) = self.timeline_start else {
            return Duration::ZERO;
        };
        let elapsed = now.saturating_duration_since(start);
        match (self.is_paused(), self.paused_since) {
            (true, Some(paused_since)) => {
                elapsed.saturating_sub(now.saturating_duration_since(paused_since))
            }
            _ => elapsed,
        }
    }
}

const DURATION_BUCKETS: usize = 1025;

struct DurationHistogram {
    buckets: Vec<u64>,
    count: u64,
}

impl Default for DurationHistogram {
    fn default() -> Self {
        Self {
            buckets: vec![0; DURATION_BUCKETS],
            count: 0,
        }
    }
}

impl DurationHistogram {
    fn observe(&mut self, duration: Duration) {
        let bucket = ((duration.as_micros() / 1000) as usize).min(DURATION_BUCKETS - 1);
        self.buckets[bucket] += 1;
        self.count += 1;
    }

    fn p95_milliseconds(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let target = (self.count * 95).div_ceil(100);
        let mut accumulated = 0;
        for (bucket, count) in self.buckets.iter().enumerate() {
            accumulated += count;
            if accumulated >= target {
                return bucket as f64;
            }
        }
        (DURATION_BUCKETS - 1) as f64
    }
}

fn is_late(now: Instant, deadline: Instant, period: Duration) -> bool {
    now.saturating_duration_since(deadline) > period
}

fn is_quit_key(key: crossterm::event::KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && (key.code == KeyCode::Char('q')
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)))
}

fn is_pause_key(key: crossterm::event::KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && (key.code == KeyCode::Char('p') || key.code == KeyCode::Char(' '))
}

pub fn dimensions_for_width(display_aspect: f64, width: u16) -> Result<(u16, u16)> {
    dimensions_for_width_with_cell_aspect(display_aspect, width, CHAR_WIDTH_TO_HEIGHT)
}

pub fn dimensions_for_width_with_cell_aspect(
    display_aspect: f64,
    width: u16,
    cell_aspect: f64,
) -> Result<(u16, u16)> {
    if !display_aspect.is_finite() || display_aspect <= 0.0 {
        bail!("video has an invalid displayed aspect ratio");
    }
    if !cell_aspect.is_finite() || !(0.1..=4.0).contains(&cell_aspect) {
        bail!("export cell aspect must be between 0.1 and 4");
    }
    let height = ((f64::from(width) * cell_aspect / display_aspect).round() as u16).max(1);
    validate_cell_count(width, height)?;
    Ok((width, height))
}

fn fit_dimensions(
    display_aspect: f64,
    requested_width: Option<u16>,
    terminal_width: u16,
    terminal_height: u16,
    cell_aspect: f64,
) -> Result<(u16, u16)> {
    if !display_aspect.is_finite() || display_aspect <= 0.0 {
        bail!("video has an invalid displayed aspect ratio");
    }
    let max_width = requested_width
        .unwrap_or(terminal_width)
        .min(terminal_width)
        .max(1);
    let max_height = terminal_height.max(1);
    let grid_aspect = display_aspect / cell_aspect.max(0.1);
    let (width, height) = if max_width as f64 / max_height as f64 > grid_aspect {
        (
            ((max_height as f64 * grid_aspect).round() as u16).max(1),
            max_height,
        )
    } else {
        (
            max_width,
            ((max_width as f64 / grid_aspect).round() as u16).max(1),
        )
    };
    validate_cell_count(width, height)?;
    Ok((width, height))
}

fn validate_cell_count(width: u16, height: u16) -> Result<()> {
    let cells = usize::from(width) * usize::from(height);
    if cells > MAX_CELLS {
        bail!("output is too large ({width}x{height} cells)");
    }
    Ok(())
}

struct TerminalGuard {
    stdout: io::Stdout,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("cannot enable terminal input")?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, Hide, Clear(ClearType::All)) {
            let _ = terminal::disable_raw_mode();
            return Err(error).context("cannot initialize terminal playback");
        }
        Ok(Self { stdout })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            self.stdout,
            crossterm::style::ResetColor,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::{
        is_late, DurationHistogram, PlaybackClock, PlaybackOptions, PrepareMessage, PreparedWorker,
    };
    use crate::render::{
        BrailleThreshold, ColorFit, ColorReconstruction, ColorStyle, ContrastMode, Dither,
        GlyphFit, GlyphMode, GlyphSearch, Quality, RasterPaint,
    };

    fn playback_tones(
        input: &Path,
        info: &crate::probe::VideoInfo,
        reconstruction: ColorReconstruction,
        readability: f32,
    ) -> Vec<crate::render::ToneCell> {
        let charset = b" .:-=+*#%@";
        let options = PlaybackOptions {
            requested_width: Some(1),
            fps: 1.0,
            charset,
            invert: false,
            color: true,
            gray: false,
            cell_aspect: 0.5,
            crop: None,
            quality: Quality::Balanced,
            glyph_mode: GlyphMode::Ascii,
            braille_threshold: BrailleThreshold::Fixed,
            dither: Dither::None,
            contrast: ContrastMode::Stable,
            color_fit: ColorFit::TwoColor,
            color_reconstruction: reconstruction,
            ascii_readability: readability,
            color_style: ColorStyle::Natural,
            glyph_search: GlyphSearch::Exhaustive,
            glyph_fit: GlyphFit::Optimized,
            raster_paint: RasterPaint::Optimized,
            reuse_static: false,
            temporal_stability: false,
            scaler: crate::export_options::Scaler::Lanczos,
            hwaccel: crate::export_options::HwAccel::Off,
            exposure: 0.0,
            saturation: 1.0,
            gamma: 1.0,
        };
        let mut worker = PreparedWorker::start(input, info, 1, 1, 2, 4, &options).unwrap();
        let frame = match worker.recv_timeout(Duration::from_secs(5)).unwrap() {
            PrepareMessage::Frame(frame) => frame,
            PrepareMessage::Error(error) => panic!("playback worker failed: {error:#}"),
        };
        worker.cancel_and_join();
        frame.tones
    }

    #[test]
    fn playback_worker_passes_perceptual_reconstruction_to_its_rasterizer() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("playback-colors.mkv");
        let output = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=32x32:rate=1:duration=1",
                "-frames:v",
                "1",
                "-c:v",
                "ffv1",
                "-y",
            ])
            .arg(&input)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "ffmpeg fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let info = crate::probe::probe(&input).unwrap();
        let legacy = playback_tones(&input, &info, ColorReconstruction::Legacy, 0.0);
        let perceptual = playback_tones(&input, &info, ColorReconstruction::Perceptual, 1.0);
        assert_eq!(legacy.len(), 1);
        assert_eq!(perceptual.len(), 1);
        assert_ne!(
            legacy[0], perceptual[0],
            "interactive playback worker should pass the reconstruction mode and readability into two-color fitting"
        );
    }

    #[test]
    fn pause_and_resize_hold_the_same_deadline_then_shift_the_clock() {
        let start = Instant::now();
        let period = Duration::from_millis(100);
        let mut clock = PlaybackClock::default();
        clock.start_if_needed(start);
        let original_deadline = clock.deadline(8, period).unwrap();

        let paused = start + Duration::from_millis(250);
        clock.set_user_pause(true, paused);
        clock.set_size_pause(true, paused + Duration::from_millis(100));
        clock.set_user_pause(false, paused + Duration::from_millis(500));
        assert!(clock.is_paused(), "small terminal keeps playback paused");
        clock.set_size_pause(false, paused + Duration::from_secs(2));
        assert!(!clock.is_paused());

        let resumed = paused + Duration::from_secs(2);
        assert_eq!(
            clock.deadline(8, period),
            Some(original_deadline + resumed.duration_since(paused))
        );
        assert_eq!(
            clock.active_elapsed(resumed),
            resumed.duration_since(start) - resumed.duration_since(paused)
        );
    }

    #[test]
    fn frame_drop_deadline_has_one_period_of_lateness_tolerance() {
        let deadline = Instant::now();
        let period = Duration::from_millis(16);
        assert!(!is_late(
            deadline - Duration::from_millis(1),
            deadline,
            period
        ));
        assert!(!is_late(deadline + period, deadline, period));
        assert!(is_late(
            deadline + period + Duration::from_nanos(1),
            deadline,
            period
        ));
    }

    #[test]
    fn render_latency_p95_uses_a_bounded_histogram() {
        let mut histogram = DurationHistogram::default();
        for millis in 1..=100 {
            histogram.observe(Duration::from_millis(millis));
        }
        assert_eq!(histogram.buckets.len(), 1025);
        assert_eq!(histogram.p95_milliseconds(), 95.0);
    }
}
