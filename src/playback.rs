use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};

use crate::decoder::FfmpegDecoder;
use crate::probe::VideoInfo;
use crate::raster::{FontRasterizer, CELL_PIXEL_HEIGHT, CELL_PIXEL_WIDTH};
use crate::render::{self, ColorFit, ContrastMode, FrameRenderer, GlyphMode, Quality, ToneCell};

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
    pub dither: render::Dither,
    pub contrast: ContrastMode,
    pub color_fit: ColorFit,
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
        "Playing {}x{} video at {:.3} fps. Press q or Ctrl-C to stop.",
        info.width, info.height, options.fps
    );
    let mut terminal_guard = TerminalGuard::enter()?;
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
    let mut decoder = FfmpegDecoder::new(
        input,
        info,
        sample_width,
        sample_height,
        Some(options.fps),
        options.crop,
    )?;
    let mut renderer = FrameRenderer::default();
    let mut tone_rasterizer = FontRasterizer::new(
        width,
        height,
        options.charset,
        CELL_PIXEL_WIDTH,
        CELL_PIXEL_HEIGHT,
        options.quality,
        (0, 0, CELL_PIXEL_WIDTH, CELL_PIXEL_HEIGHT),
        options.color_fit,
    )?;
    let mut tones: Vec<ToneCell> = Vec::with_capacity(usize::from(width) * usize::from(height));
    let mut frame_output = Vec::with_capacity(usize::from(width) * usize::from(height) * 32);
    let mut cell_buffer = Vec::with_capacity(usize::from(width) * usize::from(height));
    let channels = if info.has_alpha { 4 } else { 3 };
    let mut cell_pixel_buffer =
        Vec::with_capacity(usize::from(width) * usize::from(height) * channels);
    let started = Instant::now();
    let frame_period = Duration::from_secs_f64(1.0 / options.fps);
    let mut frame_index = 0u64;

    loop {
        if should_quit()? {
            break;
        }
        let Some(pixels) = decoder.next_frame()? else {
            break;
        };
        let frame_time =
            started + frame_period.saturating_mul(frame_index.min(u32::MAX as u64) as u32);
        if frame_index > 0 && Instant::now().saturating_duration_since(frame_time) > frame_period {
            frame_index += 1;
            continue;
        }
        if !wait_until(frame_time)? {
            break;
        }

        tones.clear();
        if options.glyph_mode == GlyphMode::Braille {
            tones.extend_from_slice(tone_rasterizer.match_braille(
                pixels,
                sample_width,
                sample_height,
                info.has_alpha,
                options.gray,
                options.invert,
                options.contrast,
                options.dither,
            )?);
        } else if options.quality == Quality::Classic
            && options.dither == render::Dither::None
            && options.contrast != ContrastMode::Adaptive
        {
            let cells = renderer.render(
                pixels,
                info.has_alpha,
                options.charset,
                options.invert,
                options.contrast == ContrastMode::Legacy,
            );
            render::source_tone_cells(cells, pixels, info.has_alpha, options.gray, &mut tones);
        } else {
            cell_buffer.clear();
            cell_pixel_buffer.clear();
            let (cells, colors) = tone_rasterizer.match_subcells(
                pixels,
                sample_width,
                sample_height,
                info.has_alpha,
                options.charset,
                options.gray,
                options.invert,
                options.contrast,
                options.dither,
            )?;
            cell_buffer.extend_from_slice(cells);
            cell_pixel_buffer.extend_from_slice(colors);
            tones.extend_from_slice(tone_rasterizer.prepare_matched_tones(
                &cell_buffer,
                &cell_pixel_buffer,
                info.has_alpha,
                options.gray,
            )?);
        }
        render::append_terminal_tones(
            &tones,
            width,
            height,
            options.color || options.gray,
            &mut frame_output,
        );
        terminal_guard
            .stdout
            .write_all(&frame_output)
            .and_then(|_| terminal_guard.stdout.flush())
            .context("could not write terminal frame")?;
        frame_index += 1;
    }

    drop(decoder);
    drop(terminal_guard);
    Ok(())
}

pub fn dimensions_for_width(display_aspect: f64, width: u16) -> Result<(u16, u16)> {
    if !display_aspect.is_finite() || display_aspect <= 0.0 {
        bail!("video has an invalid displayed aspect ratio");
    }
    let height = ((f64::from(width) * CHAR_WIDTH_TO_HEIGHT / display_aspect).round() as u16).max(1);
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

fn wait_until(deadline: Instant) -> Result<bool> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(true);
        }
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        if event::poll(wait).context("terminal input error")?
            && is_quit(event::read().context("terminal input error")?)
        {
            return Ok(false);
        }
    }
}

fn should_quit() -> Result<bool> {
    while event::poll(Duration::ZERO).context("terminal input error")? {
        if is_quit(event::read().context("terminal input error")?) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_quit(event: Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.kind == KeyEventKind::Press
                && (key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)))
    )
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
