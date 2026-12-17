use std::borrow::Cow;
use std::sync::OnceLock;

use anyhow::{bail, Result};
use rayon::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Quality {
    #[default]
    Classic,
    Balanced,
    Detail,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Dither {
    #[default]
    None,
    Bayer,
    BlueNoise,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GlyphMode {
    #[default]
    Ascii,
    Braille,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum BrailleThreshold {
    #[default]
    Fixed,
    Adaptive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GlyphSearch {
    #[default]
    Exhaustive,
    Adaptive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GlyphFit {
    Reference,
    #[default]
    Optimized,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum RasterPaint {
    Reference,
    #[default]
    Optimized,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ContrastChoice {
    #[default]
    Stable,
    Adaptive,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContrastMode {
    Legacy,
    #[default]
    Stable,
    Adaptive,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorFit {
    #[default]
    Foreground,
    TwoColor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorReconstruction {
    #[default]
    Legacy,
    Perceptual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorStyle {
    #[default]
    Natural,
    Vivid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToneCell {
    pub glyph: u8,
    pub foreground: [u8; 3],
    pub background: Option<[u8; 3]>,
    pub braille: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorTransfer {
    Srgb,
    #[default]
    Bt709,
    Smpte170m,
    Gamma22,
    Gamma28,
    Linear,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorPrimaries {
    #[default]
    Bt709,
    Smpte170m,
    Bt2020,
}

/// Apply color grading in linear light. Neutral settings return before touching
/// any bytes so existing output remains byte-identical by default.
pub fn grade_tones_with_metadata(
    tones: &mut [ToneCell],
    exposure_ev: f32,
    saturation: f32,
    gamma: f32,
    transfer: ColorTransfer,
    primaries: ColorPrimaries,
) {
    if exposure_ev == 0.0 && saturation == 1.0 && gamma == 1.0 {
        return;
    }
    let exposure = 2.0f32.powf(exposure_ev);
    for tone in tones {
        tone.foreground = grade_color(
            tone.foreground,
            exposure,
            saturation,
            gamma,
            transfer,
            primaries,
        );
        tone.background = tone
            .background
            .map(|color| grade_color(color, exposure, saturation, gamma, transfer, primaries));
    }
}

fn grade_color(
    color: [u8; 3],
    exposure: f32,
    saturation: f32,
    gamma: f32,
    transfer: ColorTransfer,
    primaries: ColorPrimaries,
) -> [u8; 3] {
    let linear = color.map(|value| transfer_to_linear(value, transfer));
    let luma = match primaries {
        ColorPrimaries::Smpte170m => 0.299 * linear[0] + 0.587 * linear[1] + 0.114 * linear[2],
        ColorPrimaries::Bt2020 => 0.2627 * linear[0] + 0.6780 * linear[1] + 0.0593 * linear[2],
        ColorPrimaries::Bt709 => 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2],
    };
    let graded = linear.map(|channel| {
        ((luma + (channel - luma) * saturation) * exposure)
            .clamp(0.0, 1.0)
            .powf(1.0 / gamma)
    });
    graded.map(|value| linear_to_transfer(value, transfer))
}

fn transfer_to_linear(value: u8, transfer: ColorTransfer) -> f32 {
    let value = f32::from(value) / 255.0;
    match transfer {
        ColorTransfer::Srgb => srgb_unit_to_linear(value),
        ColorTransfer::Bt709 | ColorTransfer::Smpte170m => {
            if value < 0.081 {
                value / 4.5
            } else {
                ((value + 0.099) / 1.099).powf(1.0 / 0.45)
            }
        }
        ColorTransfer::Gamma22 => value.powf(2.2),
        ColorTransfer::Gamma28 => value.powf(2.8),
        ColorTransfer::Linear => value,
    }
}

fn linear_to_transfer(value: f32, transfer: ColorTransfer) -> u8 {
    if transfer == ColorTransfer::Srgb {
        return linear_to_srgb(value);
    }
    let encoded = match transfer {
        ColorTransfer::Srgb => unreachable!(),
        ColorTransfer::Bt709 | ColorTransfer::Smpte170m => {
            if value < 0.018 {
                4.5 * value
            } else {
                1.099 * value.powf(0.45) - 0.099
            }
        }
        ColorTransfer::Gamma22 => value.powf(1.0 / 2.2),
        ColorTransfer::Gamma28 => value.powf(1.0 / 2.8),
        ColorTransfer::Linear => value,
    };
    (encoded.clamp(0.0, 1.0) * 255.0).round() as u8
}

impl ToneCell {
    pub fn glyph_text(self) -> char {
        if self.braille {
            char::from_u32(0x2800 + u32::from(self.glyph)).unwrap_or('\u{2800}')
        } else {
            char::from(self.glyph)
        }
    }
}

pub fn source_tone_cells(
    cells: &[u8],
    pixels: &[u8],
    alpha: bool,
    gray: bool,
    output: &mut Vec<ToneCell>,
) {
    let channels = if alpha { 4 } else { 3 };
    output.clear();
    output.reserve(cells.len().saturating_sub(output.capacity()));
    for (&glyph, pixel) in cells.iter().zip(pixels.chunks_exact(channels)) {
        let foreground = if gray {
            let luma = weighted_luma(pixel);
            [luma; 3]
        } else {
            [pixel[0], pixel[1], pixel[2]]
        };
        output.push(ToneCell {
            glyph,
            foreground,
            background: None,
            braille: false,
        });
    }
}

pub fn append_terminal_tones(
    tones: &[ToneCell],
    width: u16,
    height: u16,
    color: bool,
    output: &mut Vec<u8>,
) {
    output.clear();
    output.extend_from_slice(b"\x1b[1;1H");
    let mut last: Option<([u8; 3], Option<[u8; 3]>)> = None;
    for row in 0..usize::from(height) {
        if row > 0 {
            output.extend_from_slice(b"\x1b[");
            push_decimal(output, row as u32 + 1);
            output.extend_from_slice(b";1H");
        }
        for column in 0..usize::from(width) {
            let cell = tones[row * usize::from(width) + column];
            let blank = if cell.braille {
                cell.glyph == 0
            } else {
                cell.glyph == b' '
            };
            let needs_style = color && (!blank || cell.background.is_some());
            if needs_style {
                let next = (cell.foreground, cell.background);
                if last != Some(next) {
                    if last.is_some() {
                        output.extend_from_slice(b"\x1b[0m");
                    }
                    append_ansi_color(output, b"38;2;", cell.foreground);
                    if let Some(background) = cell.background {
                        output.extend_from_slice(b";48;2;");
                        push_decimal(output, u32::from(background[0]));
                        output.push(b';');
                        push_decimal(output, u32::from(background[1]));
                        output.push(b';');
                        push_decimal(output, u32::from(background[2]));
                    }
                    output.push(b'm');
                    last = Some(next);
                }
            } else if last.is_some_and(|(_, background)| background.is_some()) {
                output.extend_from_slice(b"\x1b[0m");
                last = None;
            }
            let mut utf8 = [0; 4];
            output.extend_from_slice(cell.glyph_text().encode_utf8(&mut utf8).as_bytes());
        }
        output.extend_from_slice(b"\x1b[0m");
        last = None;
    }
}

/// Serialize only changed cell runs when that costs fewer bytes than a full frame.
/// `previous` must be the last frame successfully written to the terminal.
pub fn append_terminal_diff_tones(
    previous: &[ToneCell],
    current: &[ToneCell],
    width: u16,
    height: u16,
    color: bool,
    output: &mut Vec<u8>,
    full_output: &mut Vec<u8>,
) -> bool {
    full_output.clear();
    if previous.len() != current.len() || previous.len() != usize::from(width) * usize::from(height)
    {
        append_terminal_tones(current, width, height, color, full_output);
        output.clear();
        output.extend_from_slice(full_output);
        return false;
    }
    output.clear();
    let full_lower_bound = full_frame_lower_bound(current, height);
    let mut dense = false;
    for row in 0..usize::from(height) {
        let start = row * usize::from(width);
        let mut column = 0;
        while column < usize::from(width) {
            if previous[start + column] == current[start + column] {
                column += 1;
                continue;
            }
            let run_start = column;
            while column < usize::from(width) && previous[start + column] != current[start + column]
            {
                column += 1;
            }
            output.extend_from_slice(b"\x1b[");
            push_decimal(output, (row + 1) as u32);
            output.push(b';');
            push_decimal(output, (run_start + 1) as u32);
            output.push(b'H');
            let mut last: Option<([u8; 3], Option<[u8; 3]>)> = None;
            for cell in &current[start + run_start..start + column] {
                append_styled_cell(*cell, color, &mut last, output);
            }
            output.extend_from_slice(b"\x1b[0m");
            if output.len() > full_lower_bound {
                dense = true;
                break;
            }
        }
        if dense {
            break;
        }
    }
    if dense {
        append_terminal_tones(current, width, height, color, full_output);
        output.clear();
        output.extend_from_slice(full_output);
        false
    } else {
        true
    }
}

fn full_frame_lower_bound(tones: &[ToneCell], height: u16) -> usize {
    let row_controls = (1..usize::from(height))
        .map(|row| 2 + decimal_len((row + 1) as u32) + 3)
        .sum::<usize>();
    6usize
        .saturating_add(row_controls)
        .saturating_add(usize::from(height).saturating_mul(4))
        .saturating_add(
            tones
                .iter()
                .map(|tone| tone.glyph_text().len_utf8())
                .sum::<usize>(),
        )
}

fn decimal_len(value: u32) -> usize {
    if value >= 100 {
        3
    } else if value >= 10 {
        2
    } else {
        1
    }
}

fn append_styled_cell(
    cell: ToneCell,
    color: bool,
    last: &mut Option<([u8; 3], Option<[u8; 3]>)>,
    output: &mut Vec<u8>,
) {
    let blank = if cell.braille {
        cell.glyph == 0
    } else {
        cell.glyph == b' '
    };
    let needs_style = color && (!blank || cell.background.is_some());
    if needs_style {
        let next = (cell.foreground, cell.background);
        if *last != Some(next) {
            if last.is_some() {
                output.extend_from_slice(b"\x1b[0m");
            }
            append_ansi_color(output, b"38;2;", cell.foreground);
            if let Some(background) = cell.background {
                output.extend_from_slice(b";48;2;");
                for (index, value) in background.into_iter().enumerate() {
                    if index > 0 {
                        output.push(b';');
                    }
                    push_decimal(output, u32::from(value));
                }
            }
            output.push(b'm');
            *last = Some(next);
        }
    } else if last.is_some_and(|(_, background)| background.is_some()) {
        output.extend_from_slice(b"\x1b[0m");
        *last = None;
    }
    let mut utf8 = [0; 4];
    output.extend_from_slice(cell.glyph_text().encode_utf8(&mut utf8).as_bytes());
}

fn append_ansi_color(output: &mut Vec<u8>, prefix: &[u8], color: [u8; 3]) {
    output.extend_from_slice(b"\x1b[");
    output.extend_from_slice(prefix);
    push_decimal(output, u32::from(color[0]));
    output.push(b';');
    push_decimal(output, u32::from(color[1]));
    output.push(b';');
    push_decimal(output, u32::from(color[2]));
}

impl Quality {
    pub fn sample_factor(self) -> (usize, usize) {
        match self {
            Self::Classic => (1, 1),
            Self::Balanced => (2, 4),
            Self::Detail => (4, 8),
        }
    }
}

// Small renders are faster sequentially; only use Rayon once the frame is large enough.
pub const PARALLEL_PIXEL_THRESHOLD: usize = 262_144;

pub fn resolve_charset(value: &str) -> Result<Cow<'_, [u8]>> {
    let charset = match value {
        "classic" => Cow::Borrowed(b" .:-=+*#%@".as_slice()),
        "simple" => Cow::Borrowed(b" .:#".as_slice()),
        "binary" => Cow::Borrowed(b" #".as_slice()),
        "full" => Cow::Owned(full_charset()),
        literal => Cow::Borrowed(literal.as_bytes()),
    };
    validate_charset(&charset)?;
    Ok(charset)
}

fn full_charset() -> Vec<u8> {
    use fontdue::{Font, FontSettings};

    let font = Font::from_bytes(
        include_bytes!("../assets/fonts/LiberationMono-Regular.ttf").as_slice(),
        FontSettings::default(),
    )
    .expect("bundled font is valid");
    let mut glyphs = (b' '..=b'~')
        .map(|glyph| {
            let (_, coverage) = font.rasterize(char::from(glyph), 14.0);
            let density = coverage.iter().map(|&value| u64::from(value)).sum::<u64>();
            (glyph, density)
        })
        .collect::<Vec<_>>();
    glyphs.sort_by_key(|&(glyph, density)| (density, glyph));
    glyphs.into_iter().map(|(glyph, _)| glyph).collect()
}

pub fn validate_charset(charset: &[u8]) -> Result<()> {
    if charset.is_empty() {
        bail!("charset must contain at least one printable ASCII character");
    }
    if !charset.iter().all(|byte| (b' '..=b'~').contains(byte)) {
        bail!("charset accepts printable ASCII characters only");
    }
    Ok(())
}

/// Converts one scaled RGB/RGBA frame into reusable ASCII cells.
/// Transparent pixels are excluded from contrast normalization and remain spaces.
#[derive(Default)]
pub struct FrameRenderer {
    brightness: Vec<u8>,
    cells: Vec<u8>,
}

#[derive(Clone, Copy)]
struct CellMapping<'a> {
    charset: &'a [u8],
    invert: bool,
    alpha: bool,
    stretch: bool,
    low: u8,
    high: u8,
}

impl FrameRenderer {
    pub fn render(
        &mut self,
        pixels: &[u8],
        alpha: bool,
        charset: &[u8],
        invert: bool,
        contrast_stretch: bool,
    ) -> &[u8] {
        let channels = if alpha { 4 } else { 3 };
        let count = pixels.len() / channels;
        self.brightness.resize(count, 0);
        self.cells.resize(count, b' ');
        let parallel = count >= PARALLEL_PIXEL_THRESHOLD;

        if parallel {
            pixels
                .par_chunks_exact(channels)
                .zip(self.brightness.par_iter_mut())
                .for_each(|(pixel, brightness)| *brightness = weighted_luma(pixel));
        } else {
            for (pixel, brightness) in pixels
                .chunks_exact(channels)
                .zip(self.brightness.iter_mut())
            {
                *brightness = weighted_luma(pixel);
            }
        }

        let (low, high) = if contrast_stretch {
            self.visible_luma_range(pixels, channels, alpha, parallel)
        } else {
            (0, 255)
        };
        let stretch = contrast_stretch && low < high;
        let mapping = CellMapping {
            charset,
            invert,
            alpha,
            stretch,
            low,
            high,
        };

        if parallel {
            pixels
                .par_chunks_exact(channels)
                .zip(self.brightness.par_iter())
                .zip(self.cells.par_iter_mut())
                .for_each(|((pixel, &brightness), cell)| {
                    *cell = map_cell(pixel, brightness, mapping);
                });
        } else {
            for ((pixel, &brightness), cell) in pixels
                .chunks_exact(channels)
                .zip(self.brightness.iter())
                .zip(self.cells.iter_mut())
            {
                *cell = map_cell(pixel, brightness, mapping);
            }
        }

        &self.cells
    }

    fn visible_luma_range(
        &self,
        pixels: &[u8],
        channels: usize,
        alpha: bool,
        parallel: bool,
    ) -> (u8, u8) {
        if parallel {
            pixels
                .par_chunks_exact(channels)
                .zip(self.brightness.par_iter())
                .map(|(pixel, &brightness)| {
                    if alpha && pixel[3] == 0 {
                        (u8::MAX, 0)
                    } else {
                        (brightness, brightness)
                    }
                })
                .reduce(
                    || (u8::MAX, 0),
                    |(low_a, high_a), (low_b, high_b)| (low_a.min(low_b), high_a.max(high_b)),
                )
        } else {
            let mut range = (u8::MAX, 0);
            for (pixel, &brightness) in pixels.chunks_exact(channels).zip(&self.brightness) {
                if alpha && pixel[3] == 0 {
                    continue;
                }
                range.0 = range.0.min(brightness);
                range.1 = range.1.max(brightness);
            }
            range
        }
    }
}

pub fn weighted_luma(pixel: &[u8]) -> u8 {
    (0.299 * f64::from(pixel[0]) + 0.587 * f64::from(pixel[1]) + 0.114 * f64::from(pixel[2]))
        .round() as u8
}

/// Average straight-alpha sRGB samples in linear light. Transparent samples
/// contribute neither color nor coverage; the returned RGB is unpremultiplied.
pub fn average_linear_rgb(samples: &[[u8; 4]], alpha: bool) -> [u8; 4] {
    if samples.is_empty() {
        return [0; 4];
    }
    let mut alpha_sum = 0.0f32;
    let mut color_sum = [0.0f32; 3];
    for sample in samples {
        let opacity = if alpha {
            f32::from(sample[3]) / 255.0
        } else {
            1.0
        };
        alpha_sum += opacity;
        for channel in 0..3 {
            color_sum[channel] += srgb_to_linear(sample[channel]) * opacity;
        }
    }
    let mut result = [0u8; 4];
    if alpha_sum > f32::EPSILON {
        for channel in 0..3 {
            result[channel] = linear_to_srgb(color_sum[channel] / alpha_sum);
        }
    }
    result[3] = if alpha {
        (alpha_sum / samples.len() as f32 * 255.0).round() as u8
    } else {
        255
    };
    result
}

/// Brighten a fitted glyph color according to measured ink coverage while
/// keeping its hue and avoiding channel clipping. Black remains black.
pub fn vivid_foreground(color: [u8; 3], ink_coverage: f32) -> [u8; 3] {
    let linear = color.map(srgb_to_linear);
    let peak = linear.into_iter().fold(0.0f32, f32::max);
    if peak <= f32::EPSILON {
        return [0; 3];
    }
    let coverage = ink_coverage.clamp(0.0, 1.0);
    let nominal_gain = 1.0 + 0.65 * (1.0 - coverage);
    let gain = nominal_gain.min(1.0 / peak);
    let bright = linear.map(|channel| channel * gain);
    let luma = 0.2126 * bright[0] + 0.7152 * bright[1] + 0.0722 * bright[2];
    let saturated = bright.map(|channel| luma + (channel - luma) * 1.04);
    let saturation_peak = saturated.into_iter().fold(0.0f32, f32::max);
    let gamut_scale = if saturation_peak > 1.0 {
        1.0 / saturation_peak
    } else {
        1.0
    };
    saturated.map(|channel| linear_to_srgb(channel * gamut_scale))
}

fn srgb_to_linear(value: u8) -> f32 {
    static TABLE: OnceLock<[f32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|index| {
            let value = index as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        })
    })[usize::from(value)]
}

fn srgb_unit_to_linear(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    const LUT_SIZE: usize = 4096;
    static TABLE: OnceLock<[u8; LUT_SIZE]> = OnceLock::new();
    let index = (value.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32).round() as usize;
    TABLE.get_or_init(|| {
        std::array::from_fn(|index| {
            let value = index as f32 / (LUT_SIZE - 1) as f32;
            let encoded = if value <= 0.0031308 {
                value * 12.92
            } else {
                1.055 * value.powf(1.0 / 2.4) - 0.055
            };
            (encoded * 255.0).round() as u8
        })
    })[index]
}

fn map_cell(pixel: &[u8], brightness: u8, mapping: CellMapping<'_>) -> u8 {
    if mapping.alpha && pixel[3] == 0 {
        return b' ';
    }
    let mut value = if mapping.stretch {
        (u32::from(brightness - mapping.low) * 255 + u32::from(mapping.high - mapping.low) / 2)
            / u32::from(mapping.high - mapping.low)
    } else {
        u32::from(brightness)
    } as usize;
    if mapping.invert {
        value = 255 - value;
    }
    mapping.charset[value * (mapping.charset.len() - 1) / 255]
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct TerminalFrameOptions {
    pub alpha: bool,
    pub width: u16,
    pub height: u16,
    pub color: bool,
    pub gray: bool,
}

/// Build a complete terminal frame in a caller-owned buffer for one write.
#[allow(dead_code)]
pub fn append_terminal_frame(
    pixels: &[u8],
    cells: &[u8],
    options: TerminalFrameOptions,
    output: &mut Vec<u8>,
) {
    let TerminalFrameOptions {
        alpha,
        width,
        height,
        color,
        gray,
    } = options;
    let channels = if alpha { 4 } else { 3 };
    output.clear();
    output.extend_from_slice(b"\x1b[H");
    let mut current_color: Option<[u8; 3]> = None;
    for row in 0..height as usize {
        if row > 0 {
            output.push(b'\n');
        }
        for column in 0..width as usize {
            let index = row * width as usize + column;
            let cell = cells[index];
            if (color || gray) && cell != b' ' {
                let pixel = &pixels[index * channels..index * channels + channels];
                let (red, green, blue) = if gray {
                    let luma = u32::from(weighted_luma(pixel));
                    (luma, luma, luma)
                } else {
                    (
                        u32::from(pixel[0]),
                        u32::from(pixel[1]),
                        u32::from(pixel[2]),
                    )
                };
                let next = [red as u8, green as u8, blue as u8];
                if current_color != Some(next) {
                    output.extend_from_slice(b"\x1b[38;2;");
                    push_decimal(output, red);
                    output.push(b';');
                    push_decimal(output, green);
                    output.push(b';');
                    push_decimal(output, blue);
                    output.push(b'm');
                    current_color = Some(next);
                }
            }
            output.push(cell);
        }
        output.extend_from_slice(b"\x1b[0m");
        current_color = None;
    }
}

fn push_decimal(output: &mut Vec<u8>, value: u32) {
    if value >= 100 {
        output.push(b'0' + (value / 100) as u8);
        output.push(b'0' + ((value / 10) % 10) as u8);
        output.push(b'0' + (value % 10) as u8);
    } else if value >= 10 {
        output.push(b'0' + (value / 10) as u8);
        output.push(b'0' + (value % 10) as u8);
    } else {
        output.push(b'0' + value as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        append_terminal_diff_tones, append_terminal_frame, append_terminal_tones, resolve_charset,
        weighted_luma, FrameRenderer, ToneCell, PARALLEL_PIXEL_THRESHOLD,
    };

    #[test]
    fn resolves_presets_and_literal_charsets() {
        assert_eq!(resolve_charset("classic").unwrap().as_ref(), b" .:-=+*#%@");
        assert_eq!(resolve_charset("simple").unwrap().as_ref(), b" .:#");
        assert_eq!(resolve_charset("binary").unwrap().as_ref(), b" #");
        assert_eq!(resolve_charset("<> &").unwrap().as_ref(), b"<> &");
        assert_eq!(resolve_charset("~").unwrap().as_ref(), b"~");
        assert_eq!(
            resolve_charset(" .,-~:;=!*#$@abcXYZ").unwrap().as_ref(),
            b" .,-~:;=!*#$@abcXYZ"
        );
        let full = resolve_charset("full").unwrap();
        assert_eq!(full.len(), 95);
        assert_eq!(full[0], b' ');
        assert!(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
            .iter()
            .all(|glyph| full.contains(glyph)));
        use fontdue::{Font, FontSettings};
        let font = Font::from_bytes(
            include_bytes!("../assets/fonts/LiberationMono-Regular.ttf").as_slice(),
            FontSettings::default(),
        )
        .unwrap();
        let density = |glyph: u8| {
            font.rasterize(char::from(glyph), 14.0)
                .1
                .iter()
                .map(|&coverage| u64::from(coverage))
                .sum::<u64>()
        };
        assert!(full
            .windows(2)
            .all(|pair| density(pair[0]) <= density(pair[1])));
    }

    #[test]
    fn rejects_empty_control_and_non_ascii_charsets() {
        assert!(resolve_charset("").is_err());
        assert!(resolve_charset("a\nb").is_err());
        assert!(resolve_charset("café").is_err());
    }

    #[test]
    fn weighted_luma_uses_standard_rgb_weights() {
        assert_eq!(weighted_luma(&[255, 0, 0]), 76);
        assert_eq!(weighted_luma(&[0, 255, 0]), 150);
        assert_eq!(weighted_luma(&[0, 0, 255]), 29);
        assert_eq!(weighted_luma(&[255, 255, 255]), 255);
    }

    #[test]
    fn reduced_grid_colors_average_in_linear_light_and_weight_alpha() {
        assert_eq!(
            super::average_linear_rgb(&[[0, 0, 0, 255], [255, 255, 255, 255]], false),
            [188, 188, 188, 255]
        );
        assert_eq!(
            super::average_linear_rgb(&[[255, 0, 0, 255], [0, 0, 255, 0]], true),
            [255, 0, 0, 128]
        );
        assert_eq!(
            super::average_linear_rgb(&[[200, 80, 30, 0], [20, 240, 90, 0]], true),
            [0, 0, 0, 0]
        );
    }

    #[test]
    fn vivid_profile_brightens_ink_without_changing_black_or_clipping() {
        let natural = [90, 30, 10];
        let vivid = super::vivid_foreground(natural, 0.25);
        assert!(vivid[0] > natural[0]);
        assert!(super::weighted_luma(&vivid) > super::weighted_luma(&natural));
        assert_eq!(super::vivid_foreground([0, 0, 0], 0.1), [0, 0, 0]);
        assert!(super::vivid_foreground([255, 100, 25], 0.2)[0] >= 254);
    }

    #[test]
    fn contrast_stretch_and_inversion_map_the_visible_endpoints() {
        let pixels = [0, 0, 0, 255, 255, 255];
        let mut renderer = FrameRenderer::default();
        assert_eq!(renderer.render(&pixels, false, b"ABC", false, true), b"AC");
        assert_eq!(renderer.render(&pixels, false, b"ABC", true, true), b"CA");

        let flat = [128, 128, 128];
        assert_eq!(renderer.render(&flat, false, b"ABC", false, true), b"B");
    }

    #[test]
    fn default_classic_preset_keeps_black_blank_and_white_visible() {
        let pixels = [0, 0, 0, 255, 255, 255];
        let classic = resolve_charset("classic").unwrap();
        let mut renderer = FrameRenderer::default();
        assert_eq!(
            renderer.render(&pixels, false, &classic, false, true),
            b" @"
        );
        assert_eq!(renderer.render(&pixels, false, &classic, true, true), b"@ ");
    }

    #[test]
    fn terminal_frame_emits_only_changed_ansi_colors() {
        let pixels = [12, 34, 56, 12, 34, 56];
        let mut output = Vec::new();
        append_terminal_frame(
            &pixels,
            b"##",
            super::TerminalFrameOptions {
                alpha: false,
                width: 2,
                height: 1,
                color: true,
                gray: false,
            },
            &mut output,
        );
        assert_eq!(
            output
                .windows(4)
                .filter(|window| *window == b"\x1b[38")
                .count(),
            1
        );
    }

    #[test]
    fn terminal_tone_cells_emit_shared_foreground_and_background_once() {
        let tone = super::ToneCell {
            glyph: b'@',
            foreground: [200, 190, 180],
            background: Some([20, 30, 40]),
            braille: false,
        };
        let mut output = Vec::new();
        super::append_terminal_tones(&[tone, tone], 2, 1, true, &mut output);
        assert_eq!(
            output
                .windows(4)
                .filter(|window| *window == b"\x1b[38")
                .count(),
            1
        );
        assert_eq!(
            output
                .windows(4)
                .filter(|window| *window == b"48;2")
                .count(),
            1
        );
    }

    #[test]
    fn terminal_blank_tones_paint_background_and_clear_it_before_uncolored_cells() {
        let tones = [
            super::ToneCell {
                glyph: b' ',
                foreground: [220, 90, 35],
                background: Some([220, 90, 35]),
                braille: false,
            },
            super::ToneCell {
                glyph: b' ',
                foreground: [0; 3],
                background: None,
                braille: false,
            },
            super::ToneCell {
                glyph: b'@',
                foreground: [1, 2, 3],
                background: None,
                braille: false,
            },
        ];
        let mut output = Vec::new();
        super::append_terminal_tones(&tones, 3, 1, true, &mut output);

        assert!(output
            .windows(b"38;2;220;90;35;48;2;220;90;35m ".len())
            .any(|window| window == b"38;2;220;90;35;48;2;220;90;35m "));
        assert!(output
            .windows(b"\x1b[0m \x1b[38;2;1;2;3m@".len())
            .any(|window| window == b"\x1b[0m \x1b[38;2;1;2;3m@"));
    }

    #[test]
    fn full_tone_frame_addresses_rows_without_raw_mode_line_feed() {
        let tones = [ToneCell {
            glyph: b'a',
            foreground: [1, 2, 3],
            background: None,
            braille: false,
        }; 8];
        for width in [5, 8] {
            let mut output = Vec::new();
            append_terminal_tones(&tones[..width], width as u16, 1, false, &mut output);
            assert!(output.starts_with(b"\x1b[1;1H"));
            assert!(!output.contains(&b'\n'));
            assert_eq!(output.iter().filter(|&&byte| byte == b'a').count(), width);
        }
        let mut two_rows = Vec::new();
        append_terminal_tones(&tones, 4, 2, false, &mut two_rows);
        assert!(two_rows.windows(6).any(|window| window == b"\x1b[2;1H"));
        assert!(!two_rows.contains(&b'\n'));
    }

    #[test]
    fn dirty_tone_update_uses_byte_cost_and_repaints_stale_backgrounds() {
        let old = [ToneCell {
            glyph: b' ',
            foreground: [8, 9, 10],
            background: Some([8, 9, 10]),
            braille: false,
        }; 20];
        let mut new = old;
        new[11] = ToneCell {
            glyph: b'X',
            foreground: [200, 30, 40],
            background: None,
            braille: false,
        };
        let mut output = Vec::new();
        let mut full_scratch = Vec::new();
        assert!(append_terminal_diff_tones(
            &old,
            &new,
            10,
            2,
            true,
            &mut output,
            &mut full_scratch,
        ));
        assert!(output.starts_with(b"\x1b[2;2H"));
        assert!(output.windows(4).any(|window| window == b"\x1b[0m"));
        assert!(output.ends_with(b"\x1b[0m"));
        let mut full = Vec::new();
        append_terminal_tones(&new, 10, 2, true, &mut full);
        assert!(
            output.len() * 2 < full.len(),
            "dirty update {} B vs full {} B",
            output.len(),
            full.len()
        );

        let mut identical = Vec::new();
        assert!(append_terminal_diff_tones(
            &new,
            &new,
            10,
            2,
            true,
            &mut identical,
            &mut full_scratch,
        ));
        assert!(identical.is_empty());

        let mut previous = Vec::new();
        assert!(!append_terminal_diff_tones(
            &[],
            &new,
            10,
            2,
            true,
            &mut previous,
            &mut full_scratch,
        ));
        assert_eq!(previous, full);

        let changed = [ToneCell {
            glyph: b'Z',
            foreground: [1, 2, 3],
            background: None,
            braille: false,
        }; 20];
        let mut fallback = Vec::new();
        assert!(!append_terminal_diff_tones(
            &old,
            &changed,
            10,
            2,
            true,
            &mut fallback,
            &mut full_scratch,
        ));
        let mut expected = Vec::new();
        append_terminal_tones(&changed, 10, 2, true, &mut expected);
        assert_eq!(fallback, expected);
    }

    #[test]
    fn transparent_pixels_stay_blank_and_do_not_change_stretch_range() {
        let pixels = [
            255, 0, 0, 0, // fully transparent red
            0, 0, 0, 255, // opaque black
            255, 255, 255, 255, // opaque white
        ];
        let mut renderer = FrameRenderer::default();
        assert_eq!(renderer.render(&pixels, true, b"ABC", false, true), b" AC");
        assert_eq!(renderer.render(&pixels, true, b"ABC", true, true), b" CA");
    }

    #[test]
    fn parallel_rendering_maps_a_large_frame_deterministically() {
        let mut pixels = Vec::with_capacity(PARALLEL_PIXEL_THRESHOLD * 3);
        for index in 0..PARALLEL_PIXEL_THRESHOLD {
            let value = match index % 3 {
                0 => 0,
                1 => 128,
                _ => 255,
            };
            pixels.extend_from_slice(&[value, value, value]);
        }

        let mut renderer = FrameRenderer::default();
        let cells = renderer.render(&pixels, false, b"ABC", false, false);
        assert_eq!(cells.len(), PARALLEL_PIXEL_THRESHOLD);
        assert!(cells
            .iter()
            .enumerate()
            .all(|(index, cell)| *cell == b"ABC"[index % 3]));
    }

    #[test]
    fn gray_terminal_output_uses_equal_rgb_channels() {
        let pixels = [100, 50, 0];
        let cells = b"x";
        let mut output = Vec::new();
        append_terminal_frame(
            &pixels,
            cells,
            super::TerminalFrameOptions {
                alpha: false,
                width: 1,
                height: 1,
                color: false,
                gray: true,
            },
            &mut output,
        );
        assert!(output
            .windows(b"\x1b[38;2;59;59;59m".len())
            .any(|window| window == b"\x1b[38;2;59;59;59m"));
    }
}
