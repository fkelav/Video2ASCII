use anyhow::{anyhow, bail, Result};
use fontdue::{Font, FontSettings};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::render::weighted_luma;
use crate::render::{ColorFit, ContrastMode, Dither, Quality, ToneCell};

pub const CELL_PIXEL_WIDTH: u32 = 8;
pub const CELL_PIXEL_HEIGHT: u32 = 16;
const GLYPH_SIZE: f32 = 14.0;
const MAX_RGB_FRAME_BYTES: usize = 128 * 1024 * 1024;
const MAX_NATIVE_GLYPH_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_NATIVE_GLYPH_BYTES: usize = 256 * 1024;
const MAX_NATIVE_GLYPH_SCALE: f32 = 8.0;
const FONT_DATA: &[u8] = include_bytes!("../assets/fonts/LiberationMono-Regular.ttf");

struct GlyphMask {
    width: usize,
    height: usize,
    x: isize,
    y: isize,
    coverage: Vec<u8>,
    mean_coverage: f32,
    balanced_coverage: [f32; 32],
    detail_coverage: [f32; 32],
}

type FittedColors = Option<([u8; 3], [u8; 3])>;

#[derive(Default)]
struct ExposureNormalizer {
    low: Option<f32>,
    high: f32,
    mean: f32,
}

impl ExposureNormalizer {
    fn update(&mut self, histogram: &[usize; 256], count: usize) -> (u8, u8) {
        if count == 0 {
            return (0, 255);
        }
        let percentile = |target: f32| -> f32 {
            let threshold = (count as f32 * target).ceil() as usize;
            let mut accumulated = 0usize;
            histogram
                .iter()
                .position(|amount| {
                    accumulated += amount;
                    accumulated >= threshold.max(1)
                })
                .unwrap_or(255) as f32
                / 255.0
        };
        let target_low = percentile(0.02);
        let target_high = percentile(0.98);
        let frame_mean = histogram
            .iter()
            .enumerate()
            .map(|(value, amount)| value as f32 * *amount as f32)
            .sum::<f32>()
            / count as f32
            / 255.0;
        let cut = self.low.is_none() || (frame_mean - self.mean).abs() > 0.20;
        if cut {
            self.low = Some(target_low);
            self.high = target_high;
        } else {
            let low = self.low.unwrap_or(target_low);
            self.low = Some(low * 0.85 + target_low * 0.15);
            self.high = self.high * 0.85 + target_high * 0.15;
        }
        self.mean = frame_mean;
        let low = self.low.unwrap_or(target_low);
        let high = self.high.max(low + 0.35).min(1.0).max(low + 1.0 / 255.0);
        (
            (low * 255.0).round() as u8,
            (high * 255.0).round().min(255.0) as u8,
        )
    }
}

/// A fixed 8×16 cell rasterizer with glyph masks cached for one character set.
pub struct FontRasterizer {
    cell_width: u16,
    cell_height: u16,
    width: u32,
    height: u32,
    glyphs: Vec<Option<GlyphMask>>,
    font: Font,
    native_glyphs: HashMap<(u8, u16, u16), GlyphMask>,
    native_glyph_cache_bytes: usize,
    uncached_native_glyphs: HashSet<(u8, u16, u16)>,
    rgb: Vec<u8>,
    quality: Quality,
    content_rect: (u32, u32, u32, u32),
    selected_cells: Vec<u8>,
    averaged_pixels: Vec<u8>,
    exposure: ExposureNormalizer,
    tones: Vec<ToneCell>,
    color_fit: ColorFit,
    matched_colors: Vec<Option<([u8; 3], [u8; 3])>>,
}

impl FontRasterizer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cell_width: u16,
        cell_height: u16,
        charset: &[u8],
        width: u32,
        height: u32,
        quality: Quality,
        content_rect: (u32, u32, u32, u32),
        color_fit: ColorFit,
    ) -> Result<Self> {
        let frame_bytes = usize::try_from(width)
            .ok()
            .and_then(|width| {
                usize::try_from(height)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .and_then(|pixels| pixels.checked_mul(3))
            .filter(|bytes| *bytes <= MAX_RGB_FRAME_BYTES)
            .ok_or_else(|| anyhow!("raster frame exceeds the 128 MiB safety limit"))?;
        let font = Font::from_bytes(FONT_DATA, FontSettings::default())
            .map_err(|error| anyhow!("cannot load bundled Liberation Mono font: {error}"))?;
        let mut glyphs = (0..128).map(|_| None).collect::<Vec<Option<GlyphMask>>>();
        for &byte in charset {
            if glyphs[byte as usize].is_some() {
                continue;
            }
            let (metrics, coverage) = font.rasterize(char::from(byte), GLYPH_SIZE);
            let x = ((CELL_PIXEL_WIDTH as f32 - metrics.advance_width) / 2.0).round() as isize
                + metrics.xmin as isize;
            let baseline = (CELL_PIXEL_HEIGHT as f32 * 0.78).round() as isize;
            let y = baseline - metrics.ymin as isize - metrics.height as isize;
            let mut coverage_sum = 0u64;
            let mut coverage_count = 0u64;
            for cy in 0..CELL_PIXEL_HEIGHT as isize {
                for cx in 0..CELL_PIXEL_WIDTH as isize {
                    let gx = cx - x;
                    let gy = cy - y;
                    if gx >= 0
                        && gy >= 0
                        && gx < metrics.width as isize
                        && gy < metrics.height as isize
                    {
                        coverage_sum +=
                            u64::from(coverage[gy as usize * metrics.width + gx as usize]);
                    }
                    coverage_count += 1;
                }
            }
            let mut glyph = GlyphMask {
                width: metrics.width,
                height: metrics.height,
                x,
                y,
                coverage,
                mean_coverage: coverage_sum as f32 / coverage_count as f32 / 255.0,
                balanced_coverage: [0.0; 32],
                detail_coverage: [0.0; 32],
            };
            glyph.balanced_coverage = glyph_coverage_grid_slow(&glyph, 2, 4);
            glyph.detail_coverage = glyph_coverage_grid_slow(&glyph, 4, 8);
            glyphs[byte as usize] = Some(glyph);
        }

        Ok(Self {
            cell_width,
            cell_height,
            width,
            height,
            glyphs,
            font,
            native_glyphs: HashMap::new(),
            native_glyph_cache_bytes: 0,
            uncached_native_glyphs: HashSet::new(),
            rgb: vec![0; frame_bytes],
            quality,
            content_rect,
            selected_cells: Vec::new(),
            averaged_pixels: Vec::new(),
            exposure: ExposureNormalizer::default(),
            tones: Vec::new(),
            color_fit,
            matched_colors: Vec::new(),
        })
    }

    pub fn pixel_dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Select one glyph per cell by fitting its cached mask to the decoder's
    /// 2x4 or 4x8 subcell samples. Returns reusable glyph and color buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn match_subcells(
        &mut self,
        samples: &[u8],
        sample_width: u16,
        sample_height: u16,
        alpha: bool,
        charset: &[u8],
        gray: bool,
        invert: bool,
        contrast: ContrastMode,
        dither: Dither,
    ) -> Result<(&[u8], &[u8])> {
        let (factor_x, factor_y) = self.quality.sample_factor();
        let expected_width = usize::from(self.cell_width) * factor_x;
        let expected_height = usize::from(self.cell_height) * factor_y;
        if usize::from(sample_width) != expected_width
            || usize::from(sample_height) != expected_height
        {
            bail!("subcell matcher received a mismatched sample grid");
        }
        let channels = if alpha { 4 } else { 3 };
        if samples.len() != expected_width * expected_height * channels {
            bail!("subcell matcher received a mismatched frame size");
        }
        let mut min_luma = 255u8;
        let mut max_luma = 0u8;
        let mut histogram = [0usize; 256];
        let mut visible_count = 0usize;
        for pixel in samples.chunks_exact(channels) {
            if alpha && pixel[3] == 0 {
                continue;
            }
            let luma = weighted_luma(pixel);
            min_luma = min_luma.min(luma);
            max_luma = max_luma.max(luma);
            histogram[usize::from(luma)] += 1;
            visible_count += 1;
        }
        if contrast == ContrastMode::Adaptive {
            (min_luma, max_luma) = self.exposure.update(&histogram, visible_count);
        }
        let stretch = (contrast == ContrastMode::Legacy || contrast == ContrastMode::Adaptive)
            && min_luma < max_luma;
        let cell_count = usize::from(self.cell_width) * usize::from(self.cell_height);
        self.selected_cells.resize(cell_count, b' ');
        self.averaged_pixels.resize(cell_count * channels, 0);
        let glyphs = &self.glyphs;
        let color_fit = self.color_fit;
        let color_match = color_fit == ColorFit::TwoColor
            && !alpha
            && !gray
            && !stretch
            && !invert
            && dither == Dither::None;
        self.matched_colors.resize(cell_count, None);
        if cell_count * factor_x * factor_y >= 32_768 {
            self.selected_cells
                .par_iter_mut()
                .zip(self.averaged_pixels.par_chunks_mut(channels))
                .zip(self.matched_colors.par_iter_mut())
                .enumerate()
                .for_each(|(cell_index, ((glyph_out, color_out), fitted_out))| {
                    let (glyph, color, fitted_colors) = fit_subcell_cell(
                        samples,
                        expected_width,
                        channels,
                        alpha,
                        charset,
                        glyphs,
                        color_fit,
                        color_match,
                        cell_index,
                        usize::from(self.cell_width),
                        factor_x,
                        factor_y,
                        min_luma,
                        max_luma,
                        stretch,
                        invert,
                        dither,
                    );
                    *glyph_out = glyph;
                    color_out.copy_from_slice(&color[..channels]);
                    *fitted_out = fitted_colors;
                });
        } else {
            for (cell_index, (glyph_out, color_out)) in self
                .selected_cells
                .iter_mut()
                .zip(self.averaged_pixels.chunks_mut(channels))
                .enumerate()
            {
                let (glyph, color, fitted_colors) = fit_subcell_cell(
                    samples,
                    expected_width,
                    channels,
                    alpha,
                    charset,
                    glyphs,
                    color_fit,
                    color_match,
                    cell_index,
                    usize::from(self.cell_width),
                    factor_x,
                    factor_y,
                    min_luma,
                    max_luma,
                    stretch,
                    invert,
                    dither,
                );
                *glyph_out = glyph;
                color_out.copy_from_slice(&color[..channels]);
                self.matched_colors[cell_index] = fitted_colors;
            }
        }
        Ok((&self.selected_cells, &self.averaged_pixels))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn match_braille(
        &mut self,
        samples: &[u8],
        sample_width: u16,
        sample_height: u16,
        alpha: bool,
        gray: bool,
        invert: bool,
        contrast: ContrastMode,
        dither: Dither,
    ) -> Result<&[ToneCell]> {
        let expected_width = usize::from(self.cell_width) * 2;
        let expected_height = usize::from(self.cell_height) * 4;
        let channels = if alpha { 4 } else { 3 };
        if usize::from(sample_width) != expected_width
            || usize::from(sample_height) != expected_height
            || samples.len() != expected_width * expected_height * channels
        {
            bail!("Braille renderer received a mismatched subcell frame");
        }
        let mut min_luma = 255u8;
        let mut max_luma = 0u8;
        let mut histogram = [0usize; 256];
        let mut visible_count = 0usize;
        for pixel in samples.chunks_exact(channels) {
            if alpha && pixel[3] == 0 {
                continue;
            }
            let value = weighted_luma(pixel);
            min_luma = min_luma.min(value);
            max_luma = max_luma.max(value);
            histogram[usize::from(value)] += 1;
            visible_count += 1;
        }
        if contrast == ContrastMode::Adaptive {
            (min_luma, max_luma) = self.exposure.update(&histogram, visible_count);
        }
        let cell_count = usize::from(self.cell_width) * usize::from(self.cell_height);
        self.tones.clear();
        for cell in 0..cell_count {
            let col = cell % usize::from(self.cell_width);
            let row = cell / usize::from(self.cell_width);
            let mut mask = 0u8;
            let mut colors = [0u64; 3];
            let mut lit_colors = [0u64; 3];
            let mut dark_colors = [0u64; 3];
            let mut used = 0usize;
            let mut lit_used = 0usize;
            let mut dark_used = 0usize;
            for sy in 0..4 {
                for sx in 0..2 {
                    let offset = ((row * 4 + sy) * expected_width + col * 2 + sx) * channels;
                    let pixel = &samples[offset..offset + channels];
                    if alpha && pixel[3] == 0 {
                        continue;
                    }
                    let mut luma = weighted_luma(pixel);
                    if (contrast == ContrastMode::Legacy || contrast == ContrastMode::Adaptive)
                        && min_luma < max_luma
                    {
                        luma = (((f32::from(luma) - f32::from(min_luma)) * 255.0
                            / f32::from(max_luma - min_luma))
                        .clamp(0.0, 255.0)) as u8;
                    }
                    if invert {
                        luma = 255 - luma;
                    }
                    if dither == Dither::Bayer {
                        luma = bayer_quantize(luma, col * 2 + sx, row * 4 + sy);
                    }
                    if luma >= 128 {
                        mask |= braille_bit(sx, sy);
                        for ch in 0..3 {
                            lit_colors[ch] += u64::from(pixel[ch]);
                        }
                        lit_used += 1;
                    } else {
                        for ch in 0..3 {
                            dark_colors[ch] += u64::from(pixel[ch]);
                        }
                        dark_used += 1;
                    }
                    for ch in 0..3 {
                        colors[ch] += u64::from(pixel[ch]);
                    }
                    used += 1;
                }
            }
            let mut foreground = if used == 0 {
                [0; 3]
            } else {
                colors.map(|value| (value / used as u64) as u8)
            };
            if gray && used > 0 {
                foreground = [weighted_luma(&foreground); 3];
            }
            let background = if self.color_fit == ColorFit::TwoColor {
                let mut lit = if lit_used > 0 {
                    lit_colors.map(|value| (value / lit_used as u64) as u8)
                } else {
                    [0; 3]
                };
                let mut dark = if dark_used > 0 {
                    dark_colors.map(|value| (value / dark_used as u64) as u8)
                } else {
                    [0; 3]
                };
                if gray {
                    lit = [weighted_luma(&lit); 3];
                    dark = [weighted_luma(&dark); 3];
                }
                foreground = lit;
                Some(dark)
            } else {
                None
            };
            self.tones.push(ToneCell {
                glyph: mask,
                foreground,
                background,
                braille: true,
            });
        }
        Ok(&self.tones)
    }

    pub fn prepared_tones(&self) -> &[ToneCell] {
        &self.tones
    }

    fn cache_native_glyph(&mut self, character: u8, cell_width: usize, cell_height: usize) {
        let (Ok(cell_width), Ok(cell_height)) =
            (u16::try_from(cell_width), u16::try_from(cell_height))
        else {
            return;
        };
        let key = (character, cell_width, cell_height);
        if self.native_glyphs.contains_key(&key) || self.uncached_native_glyphs.contains(&key) {
            return;
        }
        let scale = f32::from(cell_height) / CELL_PIXEL_HEIGHT as f32;
        if !(0.0..=MAX_NATIVE_GLYPH_SCALE).contains(&scale) || scale == 0.0 {
            self.uncached_native_glyphs.insert(key);
            return;
        }
        let size = GLYPH_SIZE * scale;
        let (metrics, coverage) = self.font.rasterize(char::from(character), size);
        let mask_bytes = coverage.len();
        if mask_bytes > MAX_NATIVE_GLYPH_BYTES
            || self.native_glyph_cache_bytes.saturating_add(mask_bytes)
                > MAX_NATIVE_GLYPH_CACHE_BYTES
        {
            self.uncached_native_glyphs.insert(key);
            return;
        }
        let x = ((f32::from(cell_width) - metrics.advance_width) / 2.0).round() as isize
            + metrics.xmin as isize;
        let baseline = (f32::from(cell_height) * 0.78).round() as isize;
        let y = baseline - metrics.ymin as isize - metrics.height as isize;
        self.native_glyph_cache_bytes += mask_bytes;
        self.native_glyphs.insert(
            key,
            GlyphMask {
                width: metrics.width,
                height: metrics.height,
                x,
                y,
                coverage,
                mean_coverage: 0.0,
                balanced_coverage: [0.0; 32],
                detail_coverage: [0.0; 32],
            },
        );
    }

    fn cache_tone_glyphs(&mut self, tones: &[ToneCell]) {
        let cell_width = usize::from(self.cell_width);
        let cell_height = usize::from(self.cell_height);
        let (_, _, content_width, content_height) = self.content_rect;
        let mut keys = HashSet::new();
        for (index, tone) in tones.iter().enumerate() {
            if tone.braille || tone.glyph == b' ' {
                continue;
            }
            let col = index % cell_width;
            let row = index / cell_width;
            let x0 = col * content_width as usize / cell_width;
            let x1 = (col + 1) * content_width as usize / cell_width;
            let y0 = row * content_height as usize / cell_height;
            let y1 = (row + 1) * content_height as usize / cell_height;
            keys.insert((tone.glyph, (x1 - x0).max(1), (y1 - y0).max(1)));
        }
        for (glyph, width, height) in keys {
            self.cache_native_glyph(glyph, width, height);
        }
    }

    fn logical_coverage(mask: &GlyphMask, x: usize, y: usize) -> u8 {
        let gx = x as isize - mask.x;
        let gy = y as isize - mask.y;
        if gx >= 0 && gy >= 0 && gx < mask.width as isize && gy < mask.height as isize {
            mask.coverage[gy as usize * mask.width + gx as usize]
        } else {
            0
        }
    }

    fn scaled_logical_coverage(mask: &GlyphMask, x: usize, y: usize, w: usize, h: usize) -> u8 {
        let source_x = (x as f32 + 0.5) * CELL_PIXEL_WIDTH as f32 / w as f32 - 0.5;
        let source_y = (y as f32 + 0.5) * CELL_PIXEL_HEIGHT as f32 / h as f32 - 0.5;
        let x0 = source_x.floor() as isize;
        let y0 = source_y.floor() as isize;
        let fx = source_x - x0 as f32;
        let fy = source_y - y0 as f32;
        let sample = |sx: isize, sy: isize| {
            if sx < 0
                || sy < 0
                || sx >= CELL_PIXEL_WIDTH as isize
                || sy >= CELL_PIXEL_HEIGHT as isize
            {
                0.0
            } else {
                f32::from(Self::logical_coverage(mask, sx as usize, sy as usize))
            }
        };
        let top = sample(x0, y0) * (1.0 - fx) + sample(x0 + 1, y0) * fx;
        let bottom = sample(x0, y0 + 1) * (1.0 - fx) + sample(x0 + 1, y0 + 1) * fx;
        (top * (1.0 - fy) + bottom * fy).round() as u8
    }

    pub fn paint_prepared_tones(&mut self) -> Result<&[u8]> {
        let tones = std::mem::take(&mut self.tones);
        self.paint_tones(&tones)?;
        self.tones = tones;
        Ok(&self.rgb)
    }

    fn paint_tones(&mut self, tones: &[ToneCell]) -> Result<()> {
        let expected = usize::from(self.cell_width) * usize::from(self.cell_height);
        if tones.len() != expected {
            bail!("tone rasterizer received a mismatched cell count");
        }
        self.cache_tone_glyphs(tones);
        self.rgb.fill(0);
        let pixel_width = self.width as usize;
        let cell_width = usize::from(self.cell_width);
        let cell_height = usize::from(self.cell_height);
        let (content_x, content_y, content_width, content_height) = self.content_rect;
        for (index, tone) in tones.iter().enumerate() {
            if !tone.braille && tone.glyph == b' ' && tone.background.is_none() {
                continue;
            }
            let col = index % cell_width;
            let row = index / cell_width;
            let x0 = content_x as usize + col * content_width as usize / cell_width;
            let x1 = content_x as usize + (col + 1) * content_width as usize / cell_width;
            let y0 = content_y as usize + row * content_height as usize / cell_height;
            let y1 = content_y as usize + (row + 1) * content_height as usize / cell_height;
            let cell_w = (x1 - x0).max(1);
            let cell_h = (y1 - y0).max(1);
            let native = (!tone.braille)
                .then(|| {
                    self.native_glyphs
                        .get(&(tone.glyph, cell_w as u16, cell_h as u16))
                })
                .flatten();
            let logical = (!tone.braille)
                .then(|| self.glyphs[tone.glyph as usize].as_ref())
                .flatten();
            for py in 0..cell_h {
                for px in 0..cell_w {
                    let coverage = if tone.braille {
                        let cx = px * CELL_PIXEL_WIDTH as usize / cell_w;
                        let cy = py * CELL_PIXEL_HEIGHT as usize / cell_h;
                        braille_coverage(tone.glyph, cx, cy)
                    } else if let Some(native) = native {
                        let gx = px as isize - native.x;
                        let gy = py as isize - native.y;
                        if gx >= 0
                            && gy >= 0
                            && gx < native.width as isize
                            && gy < native.height as isize
                        {
                            native.coverage[gy as usize * native.width + gx as usize]
                        } else {
                            0
                        }
                    } else if let Some(logical) = logical {
                        Self::scaled_logical_coverage(logical, px, py, cell_w, cell_h)
                    } else {
                        0
                    };
                    let offset = ((y0 + py) * pixel_width + x0 + px) * 3;
                    paint_pixel(
                        &mut self.rgb[offset..offset + 3],
                        tone.foreground,
                        tone.background,
                        coverage,
                        tone.braille
                            || tone.background.is_some()
                            || (cell_w <= CELL_PIXEL_WIDTH as usize
                                && cell_h <= CELL_PIXEL_HEIGHT as usize),
                    );
                }
            }
        }
        Ok(())
    }

    pub fn render(
        &mut self,
        cells: &[u8],
        cell_pixels: &[u8],
        alpha: bool,
        gray: bool,
    ) -> Result<&[u8]> {
        let channels = if alpha { 4 } else { 3 };
        let expected_cells = usize::from(self.cell_width) * usize::from(self.cell_height);
        if cells.len() != expected_cells || cell_pixels.len() != expected_cells * channels {
            bail!("cell rasterizer received a mismatched frame size");
        }
        self.prepare_tones(cells, cell_pixels, alpha, gray)?;
        let tones = std::mem::take(&mut self.tones);
        self.paint_tones(&tones)?;
        self.tones = tones;
        Ok(&self.rgb)
    }

    pub fn prepare_tones(
        &mut self,
        cells: &[u8],
        cell_pixels: &[u8],
        alpha: bool,
        gray: bool,
    ) -> Result<&[ToneCell]> {
        let channels = if alpha { 4 } else { 3 };
        let expected = usize::from(self.cell_width) * usize::from(self.cell_height);
        if cells.len() != expected || cell_pixels.len() != expected * channels {
            bail!("tone-cell builder received a mismatched frame size");
        }
        self.tones.clear();
        for (&glyph, pixel) in cells.iter().zip(cell_pixels.chunks_exact(channels)) {
            let foreground = if gray {
                [weighted_luma(pixel); 3]
            } else {
                [pixel[0], pixel[1], pixel[2]]
            };
            let mean_coverage = self.glyphs[glyph as usize]
                .as_ref()
                .map(|mask| mask.mean_coverage)
                .unwrap_or(0.0);
            let background_level = match self.quality {
                Quality::Classic => 0.0,
                Quality::Balanced => 0.35,
                Quality::Detail => 0.25,
            };
            let source = foreground.map(srgb_to_linear);
            let background = (self.color_fit == ColorFit::TwoColor
                && background_level > 0.0
                && mean_coverage > 0.0
                && !(alpha && pixel[3] == 0))
                .then(|| source.map(|value| linear_to_srgb(value * background_level)));
            let fitted_foreground = if self.color_fit == ColorFit::Foreground {
                foreground
            } else if background.is_some() && mean_coverage > 0.0 {
                source.map(|value| {
                    linear_to_srgb(
                        ((value - value * background_level * (1.0 - mean_coverage))
                            / mean_coverage.max(0.08))
                        .clamp(0.0, 1.0),
                    )
                })
            } else {
                foreground
            };
            self.tones.push(ToneCell {
                glyph,
                foreground: fitted_foreground,
                background,
                braille: false,
            });
        }
        Ok(&self.tones)
    }

    /// Prepare raster tones using the fitted linear-light foreground and
    /// background colors from the most recent color-aware subcell match.
    pub fn prepare_matched_tones(
        &mut self,
        cells: &[u8],
        cell_pixels: &[u8],
        alpha: bool,
        gray: bool,
    ) -> Result<&[ToneCell]> {
        self.prepare_tones(cells, cell_pixels, alpha, gray)?;
        if !gray {
            for (tone, fitted) in self.tones.iter_mut().zip(&self.matched_colors) {
                if let Some((foreground, background)) = fitted {
                    tone.foreground = *foreground;
                    tone.background = Some(*background);
                }
            }
        }
        Ok(&self.tones)
    }
}

fn braille_bit(x: usize, y: usize) -> u8 {
    match (x, y) {
        (0, 0) => 1 << 0,
        (0, 1) => 1 << 1,
        (0, 2) => 1 << 2,
        (1, 0) => 1 << 3,
        (1, 1) => 1 << 4,
        (1, 2) => 1 << 5,
        (0, 3) => 1 << 6,
        (1, 3) => 1 << 7,
        _ => 0,
    }
}

fn braille_coverage(mask: u8, x: usize, y: usize) -> u8 {
    const DOTS: [(u8, f32, f32); 8] = [
        (1 << 0, 2.0, 2.0),
        (1 << 1, 2.0, 6.0),
        (1 << 2, 2.0, 10.0),
        (1 << 3, 6.0, 2.0),
        (1 << 4, 6.0, 6.0),
        (1 << 5, 6.0, 10.0),
        (1 << 6, 2.0, 14.0),
        (1 << 7, 6.0, 14.0),
    ];
    DOTS.iter()
        .filter(|(bit, _, _)| mask & *bit != 0)
        .map(|(_, cx, cy)| {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            (((1.55 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0)) * 255.0) as u8
        })
        .max()
        .unwrap_or(0)
}

fn paint_pixel(
    pixel: &mut [u8],
    foreground: [u8; 3],
    background: Option<[u8; 3]>,
    coverage: u8,
    linear: bool,
) {
    if background.is_none() && linear {
        if coverage == 0 {
            pixel[..3].fill(0);
            return;
        }
        if coverage == 255 {
            pixel[..3].copy_from_slice(&foreground);
            return;
        }
        let table = FOREGROUND_COVERAGE.get_or_init(|| {
            let mut values = Box::new([[0u8; 256]; 256]);
            for (source, row) in values.iter_mut().enumerate() {
                let linear = srgb_to_linear(source as u8);
                for (amount, value) in row.iter_mut().enumerate() {
                    *value = linear_to_srgb(linear * amount as f32 / 255.0);
                }
            }
            values
        });
        for channel in 0..3 {
            pixel[channel] = table[usize::from(foreground[channel])][usize::from(coverage)];
        }
        return;
    }
    let coverage = f32::from(coverage) / 255.0;
    if linear {
        let foreground = foreground.map(srgb_to_linear);
        let background = background.unwrap_or([0; 3]).map(srgb_to_linear);
        for channel in 0..3 {
            let value = foreground[channel] * coverage + background[channel] * (1.0 - coverage);
            pixel[channel] = linear_to_srgb(value.min(1.0));
        }
    } else {
        for channel in 0..3 {
            pixel[channel] = (f32::from(foreground[channel]) * coverage).round() as u8;
        }
    }
}

static FOREGROUND_COVERAGE: OnceLock<Box<[[u8; 256]; 256]>> = OnceLock::new();

#[allow(clippy::too_many_arguments)]
fn fit_subcell_cell(
    samples: &[u8],
    sample_width: usize,
    channels: usize,
    alpha: bool,
    charset: &[u8],
    glyphs: &[Option<GlyphMask>],
    color_fit: ColorFit,
    color_match: bool,
    cell_index: usize,
    cell_width: usize,
    factor_x: usize,
    factor_y: usize,
    min_luma: u8,
    max_luma: u8,
    stretch: bool,
    invert: bool,
    dither: Dither,
) -> (u8, [u8; 4], FittedColors) {
    let mut luma = [0.0f32; 32];
    let mut valid = [false; 32];
    let mut color = [0u8; 4];
    let col = cell_index % cell_width;
    let row = cell_index / cell_width;
    let mut sums = [0u64; 3];
    let mut luma_sum = 0u64;
    let mut used = 0usize;
    for sy in 0..factor_y {
        for sx in 0..factor_x {
            let x = col * factor_x + sx;
            let y = row * factor_y + sy;
            let offset = (y * sample_width + x) * channels;
            let pixel = &samples[offset..offset + channels];
            if alpha && pixel[3] == 0 {
                continue;
            }
            let index = sy * factor_x + sx;
            for ch in 0..3 {
                sums[ch] += u64::from(pixel[ch]);
            }
            let mut value = weighted_luma(pixel);
            if stretch {
                value = (((f32::from(value) - f32::from(min_luma)) * 255.0
                    / f32::from(max_luma - min_luma))
                .clamp(0.0, 255.0)) as u8;
            }
            if invert {
                value = 255 - value;
            }
            if dither == Dither::Bayer {
                let bx = (col * factor_x + sx) % 4;
                let by = (row * factor_y + sy) % 4;
                value = bayer_quantize(value, bx, by);
            }
            luma_sum += u64::from(value);
            luma[index] = f32::from(value) / 255.0;
            valid[index] = true;
            used += 1;
        }
    }
    if used == 0 {
        return (b' ', color, None);
    }
    for ch in 0..3 {
        color[ch] = (sums[ch] / used as u64) as u8;
    }
    if alpha {
        color[3] = 255;
    }

    if color_fit == ColorFit::Foreground {
        let value = (luma_sum / used as u64) as usize;
        return (charset[value * (charset.len() - 1) / 255], color, None);
    }

    if color_match {
        let mut source = [[0.0f32; 3]; 32];
        let mut source_index = 0;
        for sy in 0..factor_y {
            for sx in 0..factor_x {
                let x = col * factor_x + sx;
                let y = row * factor_y + sy;
                let offset = (y * sample_width + x) * channels;
                let pixel = &samples[offset..offset + channels];
                if !(alpha && pixel[3] == 0) {
                    source[source_index] =
                        pixel[..3].try_into().unwrap_or([0; 3]).map(srgb_to_linear);
                }
                source_index += 1;
            }
        }
        let first = (0..factor_x * factor_y)
            .find(|&index| valid[index])
            .unwrap_or(0);
        let flat = (0..factor_x * factor_y).all(|index| {
            !valid[index]
                || (0..3)
                    .all(|channel| (source[index][channel] - source[first][channel]).abs() < 1e-6)
        });
        if flat {
            let fitted_color = [color[0], color[1], color[2]];
            return (charset[0], color, Some((fitted_color, fitted_color)));
        }

        let mut best = (f32::INFINITY, b' ', [0.0; 3], [0.0; 3]);
        for &character in charset {
            let Some(mask) = glyphs[character as usize].as_ref() else {
                continue;
            };
            let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
            let (foreground, background, error) =
                fit_linear_colors(&coverage, &source, &valid, factor_x * factor_y);
            if error < best.0 {
                best = (error, character, foreground, background);
            }
        }
        if best.0.is_finite() {
            return (
                best.1,
                color,
                Some((best.2.map(linear_to_srgb), best.3.map(linear_to_srgb))),
            );
        }
    }

    let mut best = (f32::INFINITY, b' ');
    for &character in charset {
        let Some(mask) = glyphs[character as usize].as_ref() else {
            continue;
        };
        let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
        let mut dot = 0.0f32;
        let mut norm = 0.0f32;
        for index in 0..factor_x * factor_y {
            let value = coverage[index];
            if valid[index] {
                dot += value * luma[index];
                norm += value * value;
            }
        }
        let foreground = if norm > f32::EPSILON {
            (dot / norm).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut error = 0.0f32;
        for index in 0..factor_x * factor_y {
            if valid[index] {
                let residual = luma[index] - foreground * coverage[index];
                error += residual * residual;
            }
        }
        if error < best.0 {
            best = (error, character);
        }
    }
    (best.1, color, None)
}

fn glyph_coverage(mask: &GlyphMask, cx: usize, cy: usize) -> f32 {
    let gx = cx as isize - mask.x;
    let gy = cy as isize - mask.y;
    if gx >= 0 && gy >= 0 && gx < mask.width as isize && gy < mask.height as isize {
        f32::from(mask.coverage[gy as usize * mask.width + gx as usize]) / 255.0
    } else {
        0.0
    }
}

fn glyph_coverage_grid(mask: &GlyphMask, factor_x: usize, factor_y: usize) -> [f32; 32] {
    match (factor_x, factor_y) {
        (2, 4) => return mask.balanced_coverage,
        (4, 8) => return mask.detail_coverage,
        _ => {}
    }
    glyph_coverage_grid_slow(mask, factor_x, factor_y)
}

fn glyph_coverage_grid_slow(mask: &GlyphMask, factor_x: usize, factor_y: usize) -> [f32; 32] {
    let mut coverage = [0.0; 32];
    for sy in 0..factor_y {
        for sx in 0..factor_x {
            let x0 = sx * CELL_PIXEL_WIDTH as usize / factor_x;
            let x1 = (sx + 1) * CELL_PIXEL_WIDTH as usize / factor_x;
            let y0 = sy * CELL_PIXEL_HEIGHT as usize / factor_y;
            let y1 = (sy + 1) * CELL_PIXEL_HEIGHT as usize / factor_y;
            let mut total = 0.0;
            for cy in y0..y1 {
                for cx in x0..x1 {
                    total += glyph_coverage(mask, cx, cy);
                }
            }
            coverage[sy * factor_x + sx] = total / ((x1 - x0) * (y1 - y0)) as f32;
        }
    }
    coverage
}

fn fit_linear_colors(
    coverage: &[f32; 32],
    source: &[[f32; 3]; 32],
    valid: &[bool; 32],
    count: usize,
) -> ([f32; 3], [f32; 3], f32) {
    let mut sum_c = 0.0;
    let mut sum_cc = 0.0;
    let mut used = 0.0;
    for index in 0..count {
        if valid[index] {
            used += 1.0;
            sum_c += coverage[index];
            sum_cc += coverage[index] * coverage[index];
        }
    }
    let determinant = used * sum_cc - sum_c * sum_c;
    let mut foreground = [0.0; 3];
    let mut background = [0.0; 3];
    for channel in 0..3 {
        let (fg, bg) = if determinant > 1e-6 {
            let mut sum_y = 0.0;
            let mut sum_cy = 0.0;
            for index in 0..count {
                if valid[index] {
                    sum_y += source[index][channel];
                    sum_cy += coverage[index] * source[index][channel];
                }
            }
            (
                ((used * sum_cy - sum_c * sum_y) / determinant).clamp(0.0, 1.0),
                ((sum_cc * sum_y - sum_c * sum_cy) / determinant).clamp(0.0, 1.0),
            )
        } else {
            let mean = (0..count)
                .filter(|&index| valid[index])
                .map(|index| source[index][channel])
                .sum::<f32>()
                / used.max(1.0);
            (mean, mean)
        };
        foreground[channel] = fg;
        background[channel] = bg;
    }
    let mut error = 0.0;
    for index in 0..count {
        if valid[index] {
            for channel in 0..3 {
                let predicted = foreground[channel] * coverage[index]
                    + background[channel] * (1.0 - coverage[index]);
                error += (source[index][channel] - predicted).powi(2);
            }
        }
    }
    (foreground, background, error)
}

fn bayer_quantize(value: u8, x: usize, y: usize) -> u8 {
    const MATRIX: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    if f32::from(value) / 255.0 > (f32::from(MATRIX[y % 4][x % 4]) + 0.5) / 16.0 {
        255
    } else {
        0
    }
}

fn srgb_to_linear(value: u8) -> f32 {
    let value = f32::from(value) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let value = if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::{paint_pixel, ExposureNormalizer, FontRasterizer};

    #[test]
    fn small_foreground_edges_blend_in_linear_light_with_black_endpoints() {
        let mut pixel = [255; 3];
        paint_pixel(&mut pixel, [128, 64, 32], None, 0, true);
        assert_eq!(pixel, [0; 3]);
        paint_pixel(&mut pixel, [128, 64, 32], None, 255, true);
        assert_eq!(pixel, [128, 64, 32]);
        paint_pixel(&mut pixel, [128, 64, 32], None, 128, true);
        assert!(pixel[0] > 80 && pixel[0] < 100);
        assert!(pixel[1] > 30 && pixel[1] < pixel[0]);
    }
    use crate::render::{ColorFit, ContrastMode, Dither, Quality};
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn mean_red(rgb: &[u8]) -> u64 {
        rgb.chunks_exact(3).map(|p| u64::from(p[0])).sum::<u64>() / (rgb.len() / 3) as u64
    }

    #[test]
    fn balanced_mode_compensates_glyph_coverage_and_preserves_padding() {
        let mut classic = FontRasterizer::new(
            1,
            1,
            b"@",
            32,
            32,
            Quality::Classic,
            (0, 8, 32, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut balanced = FontRasterizer::new(
            1,
            1,
            b"@",
            32,
            32,
            Quality::Balanced,
            (0, 8, 32, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let pixels = [128, 128, 128];
        assert!(
            balanced.prepare_tones(b"@", &pixels, false, false).unwrap()[0]
                .background
                .is_some()
        );
        let classic_frame = classic
            .render(b"@", &pixels, false, false)
            .unwrap()
            .to_vec();
        let balanced_frame = balanced
            .render(b"@", &pixels, false, false)
            .unwrap()
            .to_vec();
        assert!(mean_red(&balanced_frame) > mean_red(&classic_frame));
        assert!(balanced_frame[..8 * 32 * 3].iter().all(|value| *value == 0));
        assert!(balanced_frame[24 * 32 * 3..]
            .iter()
            .all(|value| *value == 0));
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn high_resolution_cells_have_continuous_strokes_and_no_background_holes() {
        let mut foreground = FontRasterizer::new(
            1,
            1,
            b"#",
            32,
            64,
            Quality::Classic,
            (0, 0, 32, 64),
            ColorFit::Foreground,
        )
        .unwrap();
        let frame = foreground
            .render(b"#", &[240, 80, 27], false, false)
            .unwrap();
        let colored_pixels = frame.chunks_exact(3).filter(|pixel| pixel[0] > 0).count();
        assert!(
            colored_pixels > 128,
            "native-size glyph should cover a full stroke, got {colored_pixels} pixels"
        );

        let mut two_color = FontRasterizer::new(
            1,
            1,
            b"#",
            32,
            64,
            Quality::Balanced,
            (0, 0, 32, 64),
            ColorFit::TwoColor,
        )
        .unwrap();
        let frame = two_color
            .render(b"#", &[128, 128, 128], false, false)
            .unwrap();
        assert!(
            frame
                .chunks_exact(3)
                .all(|pixel| pixel.iter().any(|channel| *channel > 0)),
            "every destination cell pixel should be foreground or fitted background"
        );
    }

    #[test]
    fn color_fit_selects_foreground_only_or_coverage_fitted_two_color() {
        let pixels = [116, 116, 116];
        let mut two_color = FontRasterizer::new(
            1,
            1,
            b"@",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut foreground = FontRasterizer::new(
            1,
            1,
            b"@",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let two = two_color
            .prepare_tones(b"@", &pixels, false, false)
            .unwrap()[0];
        let one = foreground
            .prepare_tones(b"@", &pixels, false, false)
            .unwrap()[0];
        assert!(two.background.is_some());
        assert!(one.background.is_none());
        assert_eq!(one.foreground, pixels);
    }

    #[test]
    fn foreground_subcells_use_luma_ramp_and_keep_sampled_color() {
        let mut raster = FontRasterizer::new(
            4,
            1,
            b" .:-=+*#%@",
            32,
            16,
            Quality::Balanced,
            (0, 0, 32, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let colors = [[0, 0, 0], [36, 12, 4], [124, 42, 14], [240, 80, 27]];
        let mut samples = Vec::new();
        for _ in 0..4 {
            for color in colors {
                for _ in 0..2 {
                    samples.extend_from_slice(&color);
                }
            }
        }
        let (cells, sampled) = raster
            .match_subcells(
                &samples,
                8,
                4,
                false,
                b" .:-=+*#%@",
                false,
                false,
                ContrastMode::None,
                Dither::None,
            )
            .unwrap();
        assert!(cells.windows(2).any(|pair| pair[0] != pair[1]));
        assert_eq!(sampled, [0, 0, 0, 36, 12, 4, 124, 42, 14, 240, 80, 27]);
        let cells = cells.to_vec();
        let sampled = sampled.to_vec();
        let tones = raster
            .prepare_tones(&cells, &sampled, false, false)
            .unwrap();
        assert!(tones.iter().all(|tone| tone.background.is_none()));
        assert_eq!(
            tones.iter().map(|tone| tone.foreground).collect::<Vec<_>>(),
            colors
        );
    }

    #[test]
    fn balanced_subcell_match_scores_mask_shape_not_only_average_luma() {
        let mut raster = FontRasterizer::new(
            1,
            1,
            b".#",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let dot = raster.glyphs[b'.' as usize].as_ref().unwrap();
        let mut samples = vec![0u8; 2 * 4 * 3];
        for sy in 0..4 {
            for sx in 0..2 {
                let cx = ((sx * 2 + 1) * 8 / 4).min(7);
                let cy = ((sy * 2 + 1) * 16 / 8).min(15);
                let gx = cx as isize - dot.x;
                let gy = cy as isize - dot.y;
                let value =
                    if gx >= 0 && gy >= 0 && gx < dot.width as isize && gy < dot.height as isize {
                        dot.coverage[gy as usize * dot.width + gx as usize]
                    } else {
                        0
                    };
                samples[(sy * 2 + sx) * 3..(sy * 2 + sx + 1) * 3].fill(value);
            }
        }
        let (cells, colors) = raster
            .match_subcells(
                &samples,
                2,
                4,
                false,
                b".#",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(cells, b".");
        assert_eq!(colors.len(), 3);
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn color_aware_match_preserves_an_equal_luma_chromatic_edge() {
        let mut raster = FontRasterizer::new(
            1,
            1,
            b".#@",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut samples = Vec::new();
        for _ in 0..4 {
            samples.extend_from_slice(&[255, 0, 0]);
            samples.extend_from_slice(&[0, 130, 0]);
        }
        let (cells, colors) = raster
            .match_subcells(
                &samples,
                2,
                4,
                false,
                b".#@",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        let cells = cells.to_vec();
        let colors = colors.to_vec();
        let tone = raster
            .prepare_matched_tones(&cells, &colors, false, false)
            .unwrap()[0];
        let background = tone
            .background
            .expect("color fit should retain both regions");
        assert!(
            (tone.foreground[0] > tone.foreground[1] && background[1] > background[0])
                || (tone.foreground[1] > tone.foreground[0] && background[0] > background[1]),
            "fitted colors should retain the red/green distinction: {tone:?}"
        );
        let frame = raster.paint_prepared_tones().unwrap();
        assert!(frame
            .chunks_exact(3)
            .any(|pixel| u16::from(pixel[0]) > u16::from(pixel[1]) * 2));
        assert!(frame
            .chunks_exact(3)
            .any(|pixel| u16::from(pixel[1]) > u16::from(pixel[0]) * 2));
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn color_aware_match_keeps_a_flat_source_color_flat() {
        let charset = crate::render::resolve_charset("full").unwrap();
        let mut raster = FontRasterizer::new(
            1,
            1,
            &charset,
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let samples = [220, 90, 35].repeat(2 * 4);
        let (cells, colors) = raster
            .match_subcells(
                &samples,
                2,
                4,
                false,
                &charset,
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        let cells = cells.to_vec();
        let colors = colors.to_vec();
        assert_eq!(cells, [b' ']);
        let tone = raster
            .prepare_matched_tones(&cells, &colors, false, false)
            .unwrap()[0];
        let mut terminal = Vec::new();
        crate::render::append_terminal_tones(&[tone], 1, 1, true, &mut terminal);
        assert!(terminal
            .windows(b"38;2;220;90;35;48;2;220;90;35m ".len())
            .any(|window| window == b"38;2;220;90;35;48;2;220;90;35m "));
        let frame = raster.paint_prepared_tones().unwrap();
        assert!(
            frame.chunks_exact(3).all(|pixel| {
                pixel[0].abs_diff(220) <= 1
                    && pixel[1].abs_diff(90) <= 1
                    && pixel[2].abs_diff(35) <= 1
            }),
            "cell {:?}, tones {:?}, first pixel {:?}, differing {:?}",
            cells,
            tone,
            &frame[..3],
            frame.chunks_exact(3).find(|pixel| {
                pixel[0].abs_diff(220) > 1 || pixel[1].abs_diff(90) > 1 || pixel[2].abs_diff(35) > 1
            })
        );
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn gray_two_color_match_stays_grayscale() {
        let mut raster = FontRasterizer::new(
            1,
            1,
            b".#@",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let samples = [255u8, 0, 0, 0, 130, 0].repeat(4);
        let (cells, colors) = raster
            .match_subcells(
                &samples,
                2,
                4,
                false,
                b".#@",
                true,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        let cells = cells.to_vec();
        let colors = colors.to_vec();
        raster
            .prepare_matched_tones(&cells, &colors, false, true)
            .unwrap();
        let frame = raster.paint_prepared_tones().unwrap();
        assert!(frame
            .chunks_exact(3)
            .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2]));
    }

    #[test]
    fn transparent_subcell_samples_produce_a_blank_cell() {
        let mut raster = FontRasterizer::new(
            1,
            1,
            b".#",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let samples = [255, 0, 0, 0].repeat(2 * 4);
        let (cells, colors) = raster
            .match_subcells(
                &samples,
                2,
                4,
                true,
                b".#",
                false,
                false,
                ContrastMode::Legacy,
                Dither::None,
            )
            .unwrap();
        assert_eq!(cells, b" ");
        assert_eq!(colors, [0, 0, 0, 0]);
    }

    #[test]
    fn braille_uses_deterministic_dot_bits_without_font_masks() {
        let mut raster = FontRasterizer::new(
            1,
            1,
            b" ",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut samples = vec![0u8; 2 * 4 * 3];
        samples[..3].fill(255);
        let tones = raster
            .match_braille(
                &samples,
                2,
                4,
                false,
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(tones[0].glyph, 1);
        assert!(tones[0].braille);
        assert_eq!(tones[0].glyph_text(), '\u{2801}');
        assert!(raster
            .paint_prepared_tones()
            .unwrap()
            .iter()
            .any(|value| *value != 0));
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn two_color_braille_preserves_a_flat_dark_background() {
        let samples = [56, 42, 30].repeat(2 * 4);
        let mut two_color = FontRasterizer::new(
            1,
            1,
            b" ",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut foreground_only = FontRasterizer::new(
            1,
            1,
            b" ",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let tone = two_color
            .match_braille(
                &samples,
                2,
                4,
                false,
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap()[0];
        assert_eq!(tone.glyph, 0);
        assert_eq!(tone.background, Some([56, 42, 30]));
        let rgb = two_color.paint_prepared_tones().unwrap().to_vec();
        let mean = rgb.chunks_exact(3).map(|p| u32::from(p[0])).sum::<u32>() / 128;
        assert!((52..=59).contains(&mean));

        foreground_only
            .match_braille(
                &samples,
                2,
                4,
                false,
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        let sparse = foreground_only.paint_prepared_tones().unwrap();
        assert!(sparse.iter().all(|value| *value == 0));
    }

    #[test]
    fn exposure_smoothing_is_stable_and_resets_on_a_scene_cut() {
        let mut normalizer = ExposureNormalizer::default();
        let mut first = [0usize; 256];
        first[24] = 50;
        first[210] = 50;
        let initial = normalizer.update(&first, 100);
        let steady = normalizer.update(&first, 100);
        assert_eq!(initial, steady);

        let mut changed_scene = [0usize; 256];
        changed_scene[150] = 50;
        changed_scene[245] = 50;
        let reset = normalizer.update(&changed_scene, 100);
        assert!(reset.0 > steady.0);
        assert!(reset.1 > steady.1);
    }

    #[test]
    fn exposure_percentiles_ignore_a_sparse_moving_highlight() {
        let mut normalizer = ExposureNormalizer::default();
        let mut first = [0usize; 256];
        first[48] = 990;
        first[255] = 10;
        let a = normalizer.update(&first, 1000);
        let mut second = [0usize; 256];
        second[48] = 995;
        second[220] = 5;
        let b = normalizer.update(&second, 1000);
        assert!(a.0.abs_diff(b.0) <= 1);
        assert!(a.1.abs_diff(b.1) <= 1);
    }

    #[test]
    fn ordered_bayer_thresholds_repeat_deterministically() {
        assert_eq!(super::bayer_quantize(128, 0, 0), 255);
        assert_eq!(super::bayer_quantize(128, 0, 3), 0);
        assert_eq!(
            super::bayer_quantize(128, 4, 0),
            super::bayer_quantize(128, 0, 0)
        );
    }

    #[test]
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn h264_encoding_error_is_measured_on_a_rasterized_glyph_frame() {
        let encoders = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output();
        let Ok(encoders) = encoders else { return };
        let listing = String::from_utf8_lossy(&encoders.stdout);
        let h264_encoder = if listing.contains("libx264") {
            "libx264"
        } else if listing.contains("libopenh264") {
            "libopenh264"
        } else {
            return;
        };
        let mut raster = FontRasterizer::new(
            8,
            4,
            b" .:-=+*#%@",
            64,
            64,
            Quality::Balanced,
            (0, 0, 64, 64),
            ColorFit::TwoColor,
        )
        .unwrap();
        let ramp = b" .:-=+*#%@";
        let cells = (0..32)
            .map(|index| ramp[index % ramp.len()])
            .collect::<Vec<_>>();
        let mut colors = vec![0u8; cells.len() * 3];
        for (index, color) in colors.chunks_exact_mut(3).enumerate() {
            let value = 24 + ((index * 47 + index / 8 * 31) % 220) as u8;
            color.fill(value);
        }
        let raw = raster
            .render(&cells, &colors, false, false)
            .unwrap()
            .to_vec();
        let output = tempfile::NamedTempFile::new().unwrap();
        let mut encoder = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pixel_format",
                "rgb24",
                "-video_size",
                "64x64",
                "-framerate",
                "30",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-c:v",
                h264_encoder,
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mp4",
            ])
            .arg(output.path())
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        encoder.stdin.take().unwrap().write_all(&raw).unwrap();
        assert!(encoder.wait().unwrap().success());
        let decoded = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(output.path())
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert_eq!(decoded.stdout.len(), raw.len());
        let mae = raw
            .iter()
            .zip(decoded.stdout.iter())
            .map(|(a, b)| a.abs_diff(*b) as u64)
            .sum::<u64>() as f64
            / raw.len() as f64;
        eprintln!("raster-to-{h264_encoder} frame MAE: {mae:.3}/255");
        assert!(
            mae < 30.0,
            "unexpectedly large H.264 raster distortion: {mae:.3}"
        );
    }
}
