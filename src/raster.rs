use anyhow::{anyhow, bail, Result};
use fontdue::{Font, FontSettings};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::render::weighted_luma;
use crate::render::{
    BrailleThreshold, ColorFit, ColorReconstruction, ColorStyle, ContrastMode, Dither, GlyphFit,
    GlyphSearch, Quality, ToneCell,
};

pub const CELL_PIXEL_WIDTH: u32 = 8;
pub const CELL_PIXEL_HEIGHT: u32 = 16;
const GLYPH_SIZE: f32 = 14.0;
const MAX_RGB_FRAME_BYTES: usize = 128 * 1024 * 1024;
const MAX_STATIC_REUSE_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_TEMPORAL_STABILITY_BYTES: usize = 32 * 1024 * 1024;
const MAX_NATIVE_GLYPH_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_NATIVE_GLYPH_BYTES: usize = 256 * 1024;
const MAX_NATIVE_GLYPH_SCALE: f32 = 8.0;
// Parallel row bands regressed on the measured 1920x1080 export workload.
const MIN_PARALLEL_PAINT_PIXELS: usize = 2_500_000;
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
    balanced_density: f32,
    detail_density: f32,
    balanced_coverage_sum: f32,
    balanced_coverage_square_sum: f32,
    detail_coverage_sum: f32,
    detail_coverage_square_sum: f32,
    balanced_nonzero: [u8; 8],
    detail_nonzero: [u8; 32],
    balanced_nonzero_count: usize,
    detail_nonzero_count: usize,
}

type FittedColors = Option<([u8; 3], [u8; 3])>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct MatchSettings {
    alpha: bool,
    gray: bool,
    invert: bool,
    contrast: ContrastMode,
    dither: Dither,
    sample_width: u16,
    sample_height: u16,
    glyph_search: GlyphSearch,
    glyph_fit: GlyphFit,
    color_fit: ColorFit,
    color_reconstruction: ColorReconstruction,
    ascii_readability: u8,
    color_style: ColorStyle,
    braille_threshold: BrailleThreshold,
    quality: Quality,
    cell_width: u16,
    cell_height: u16,
}

#[derive(Default)]
struct ExposureNormalizer {
    low: Option<f32>,
    high: f32,
    mean: f32,
}

impl ExposureNormalizer {
    #[cfg(test)]
    fn update(&mut self, histogram: &[usize; 256], count: usize) -> (u8, u8) {
        self.update_with_interval(histogram, count, 1.0 / 30.0)
    }

    fn update_with_interval(
        &mut self,
        histogram: &[usize; 256],
        count: usize,
        frame_interval_seconds: f32,
    ) -> (u8, u8) {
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
            let amount = 1.0 - (-frame_interval_seconds.max(0.0) / 0.205).exp();
            self.low = Some(low * (1.0 - amount) + target_low * amount);
            self.high = self.high * (1.0 - amount) + target_high * amount;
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
    x_boundaries: Vec<usize>,
    y_boundaries: Vec<usize>,
    glyph_keys: Vec<(u8, u16, u16)>,
    previous_tones: Vec<ToneCell>,
    dirty_flags: Vec<bool>,
    paint_state_valid: bool,
    last_raster_cells_painted: u64,
    last_raster_cleared_bytes: u64,
    quality: Quality,
    content_rect: (u32, u32, u32, u32),
    selected_cells: Vec<u8>,
    averaged_pixels: Vec<u8>,
    exposure: ExposureNormalizer,
    tones: Vec<ToneCell>,
    color_fit: ColorFit,
    color_reconstruction: ColorReconstruction,
    ascii_readability: u8,
    matched_colors: Vec<Option<([u8; 3], [u8; 3])>>,
    color_style: ColorStyle,
    braille_threshold: BrailleThreshold,
    glyph_search: GlyphSearch,
    glyph_fit: GlyphFit,
    raster_paint: crate::render::RasterPaint,
    reuse_static: bool,
    last_candidate_evaluations: u64,
    last_fit_sample_terms: u64,
    last_reused_cells: u64,
    reuse_settings: Option<MatchSettings>,
    reuse_charset: Vec<u8>,
    reuse_luma_map: [u8; 256],
    reuse_samples: Vec<u8>,
    reuse_cells: Vec<u8>,
    reuse_pixels: Vec<u8>,
    reuse_matched_colors: Vec<FittedColors>,
    reuse_flags: Vec<bool>,
    candidate_counts: Vec<u64>,
    fit_sample_term_counts: Vec<u64>,
    temporal_stability: bool,
    temporal_color_fit_enabled: bool,
    temporal_samples: Vec<u8>,
    temporal_glyphs: Vec<u8>,
    temporal_tones: Vec<ToneCell>,
    temporal_mean_luma: Option<f32>,
    exposure_ev: f32,
    saturation: f32,
    gamma: f32,
    frame_interval_seconds: f32,
    color_transfer: crate::render::ColorTransfer,
    color_primaries: crate::render::ColorPrimaries,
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
                balanced_density: 0.0,
                detail_density: 0.0,
                balanced_coverage_sum: 0.0,
                balanced_coverage_square_sum: 0.0,
                detail_coverage_sum: 0.0,
                detail_coverage_square_sum: 0.0,
                balanced_nonzero: [0; 8],
                detail_nonzero: [0; 32],
                balanced_nonzero_count: 0,
                detail_nonzero_count: 0,
            };
            glyph.balanced_coverage = glyph_coverage_grid_slow(&glyph, 2, 4);
            glyph.detail_coverage = glyph_coverage_grid_slow(&glyph, 4, 8);
            for (index, value) in glyph.balanced_coverage[..8].iter().enumerate() {
                if *value != 0.0 {
                    glyph.balanced_nonzero[glyph.balanced_nonzero_count] = index as u8;
                    glyph.balanced_nonzero_count += 1;
                }
            }
            for (index, value) in glyph.detail_coverage.iter().enumerate() {
                if *value != 0.0 {
                    glyph.detail_nonzero[glyph.detail_nonzero_count] = index as u8;
                    glyph.detail_nonzero_count += 1;
                }
            }
            glyph.balanced_density = glyph.balanced_coverage[..8].iter().sum::<f32>() / 8.0;
            glyph.detail_density = glyph.detail_coverage.iter().sum::<f32>() / 32.0;
            glyph.balanced_coverage_sum = glyph.balanced_coverage[..8].iter().sum();
            glyph.balanced_coverage_square_sum = glyph.balanced_coverage[..8]
                .iter()
                .map(|coverage| coverage * coverage)
                .sum();
            glyph.detail_coverage_sum = glyph.detail_coverage.iter().sum();
            glyph.detail_coverage_square_sum = glyph
                .detail_coverage
                .iter()
                .map(|coverage| coverage * coverage)
                .sum();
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
            x_boundaries: (0..=usize::from(cell_width))
                .map(|column| {
                    content_rect.0 as usize
                        + column * content_rect.2 as usize / usize::from(cell_width)
                })
                .collect(),
            y_boundaries: (0..=usize::from(cell_height))
                .map(|row| {
                    content_rect.1 as usize
                        + row * content_rect.3 as usize / usize::from(cell_height)
                })
                .collect(),
            glyph_keys: Vec::new(),
            previous_tones: Vec::new(),
            dirty_flags: Vec::new(),
            paint_state_valid: false,
            last_raster_cells_painted: 0,
            last_raster_cleared_bytes: 0,
            quality,
            content_rect,
            selected_cells: Vec::new(),
            averaged_pixels: Vec::new(),
            exposure: ExposureNormalizer::default(),
            tones: Vec::new(),
            color_fit,
            color_reconstruction: ColorReconstruction::Legacy,
            ascii_readability: 0,
            matched_colors: Vec::new(),
            color_style: ColorStyle::Natural,
            braille_threshold: BrailleThreshold::Fixed,
            glyph_search: GlyphSearch::Exhaustive,
            glyph_fit: GlyphFit::Optimized,
            raster_paint: crate::render::RasterPaint::Optimized,
            reuse_static: false,
            last_candidate_evaluations: 0,
            last_fit_sample_terms: 0,
            last_reused_cells: 0,
            reuse_settings: None,
            reuse_charset: Vec::new(),
            reuse_luma_map: [0; 256],
            reuse_samples: Vec::new(),
            reuse_cells: Vec::new(),
            reuse_pixels: Vec::new(),
            reuse_matched_colors: Vec::new(),
            reuse_flags: Vec::new(),
            candidate_counts: Vec::new(),
            fit_sample_term_counts: Vec::new(),
            temporal_stability: false,
            temporal_color_fit_enabled: false,
            temporal_samples: Vec::new(),
            temporal_glyphs: Vec::new(),
            temporal_tones: Vec::new(),
            temporal_mean_luma: None,
            exposure_ev: 0.0,
            saturation: 1.0,
            gamma: 1.0,
            frame_interval_seconds: 1.0 / 30.0,
            color_transfer: crate::render::ColorTransfer::Bt709,
            color_primaries: crate::render::ColorPrimaries::Bt709,
        })
    }

    pub fn set_color_style(&mut self, color_style: ColorStyle) {
        if self.color_style != color_style {
            self.reuse_settings = None;
        }
        self.color_style = color_style;
    }

    pub fn set_color_reconstruction(
        &mut self,
        reconstruction: ColorReconstruction,
        ascii_readability: f32,
    ) {
        let readability = if reconstruction == ColorReconstruction::Perceptual {
            (ascii_readability.clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            0
        };
        if self.color_reconstruction != reconstruction || self.ascii_readability != readability {
            self.reuse_settings = None;
        }
        self.color_reconstruction = reconstruction;
        self.ascii_readability = readability;
    }

    pub fn set_braille_threshold(&mut self, threshold: BrailleThreshold) {
        if self.braille_threshold != threshold {
            self.reuse_settings = None;
        }
        self.braille_threshold = threshold;
    }

    pub fn set_glyph_search(&mut self, glyph_search: GlyphSearch) {
        if self.glyph_search != glyph_search {
            self.reuse_settings = None;
        }
        self.glyph_search = glyph_search;
    }

    pub fn set_glyph_fit(&mut self, glyph_fit: GlyphFit) {
        if self.glyph_fit != glyph_fit {
            self.reuse_settings = None;
        }
        self.glyph_fit = glyph_fit;
    }

    pub fn set_raster_paint(&mut self, raster_paint: crate::render::RasterPaint) {
        if self.raster_paint != raster_paint {
            self.raster_paint = raster_paint;
            self.paint_state_valid = false;
        }
    }

    pub fn set_reuse_static(&mut self, reuse_static: bool) {
        if self.reuse_static != reuse_static {
            self.reuse_settings = None;
        }
        self.reuse_static = reuse_static;
    }

    pub fn set_temporal_stability(&mut self, enabled: bool) {
        if self.temporal_stability != enabled {
            self.temporal_samples.clear();
            self.temporal_glyphs.clear();
            self.temporal_tones.clear();
            self.temporal_mean_luma = None;
        }
        self.temporal_stability = enabled;
    }

    /// Keep a cell's glyph when its samples still closely match the frame on
    /// which that glyph was selected. Anchoring to that frame prevents gradual
    /// motion from being held forever. Colors follow the current frame except
    /// for a fitted two-color pair held together with its glyph.
    pub fn apply_temporal_stability_with_gray(
        &mut self,
        samples: &[u8],
        sample_width: u16,
        sample_height: u16,
        alpha: bool,
        gray: bool,
        tones: &mut [ToneCell],
    ) {
        if !self.temporal_stability
            || tones.len() != usize::from(self.cell_width) * usize::from(self.cell_height)
        {
            return;
        }
        let channels = if alpha { 4 } else { 3 };
        let Some(expected_len) = usize::from(sample_width)
            .checked_mul(usize::from(sample_height))
            .and_then(|pixels| pixels.checked_mul(channels))
        else {
            return;
        };
        if samples.len() != expected_len || expected_len > MAX_TEMPORAL_STABILITY_BYTES {
            self.temporal_samples.clear();
            self.temporal_glyphs.clear();
            self.temporal_tones.clear();
            self.temporal_mean_luma = None;
            return;
        }
        let has_anchor = self.temporal_samples.len() == samples.len();
        let mut frame_luma_sum = 0u64;
        let mut visible_count = 0usize;
        let mut large_sample_changes = 0usize;
        let mut large_chroma_changes = 0usize;
        for (index, pixel) in samples.chunks_exact(channels).enumerate() {
            if alpha && pixel[3] == 0 {
                continue;
            }
            let luma = weighted_luma(pixel);
            frame_luma_sum += u64::from(luma);
            visible_count += 1;
            if has_anchor {
                let offset = index * channels;
                let previous = &self.temporal_samples[offset..offset + channels];
                if luma.abs_diff(weighted_luma(previous)) >= 40 {
                    large_sample_changes += 1;
                }
                if chroma_distance(pixel, previous) >= 32 {
                    large_chroma_changes += 1;
                }
            }
        }
        let frame_mean = frame_luma_sum as f32 / visible_count.max(1) as f32;
        let scene_cut = self
            .temporal_mean_luma
            .is_some_and(|previous| (frame_mean - previous).abs() > 51.0)
            || (has_anchor && large_sample_changes.saturating_mul(5) > visible_count)
            || (has_anchor && large_chroma_changes.saturating_mul(5) > visible_count);
        self.temporal_mean_luma = Some(frame_mean);
        if self.temporal_samples.len() != samples.len()
            || self.temporal_glyphs.len() != tones.len()
            || self.temporal_tones.len() != tones.len()
            || scene_cut
        {
            self.temporal_samples.clear();
            self.temporal_samples.extend_from_slice(samples);
            self.temporal_glyphs.clear();
            self.temporal_glyphs
                .extend(tones.iter().map(|tone| tone.glyph));
            self.temporal_tones.clear();
            self.temporal_tones.extend_from_slice(tones);
            return;
        }
        let factor_x = usize::from(sample_width) / usize::from(self.cell_width).max(1);
        let factor_y = usize::from(sample_height) / usize::from(self.cell_height).max(1);
        if factor_x == 0 || factor_y == 0 {
            return;
        }
        for cell in 0..tones.len() {
            let col = cell % usize::from(self.cell_width);
            let row = cell / usize::from(self.cell_width);
            let mut total_delta = 0u32;
            let mut max_delta = 0u8;
            let mut total_chroma_delta = 0u32;
            let mut max_chroma_delta = 0u8;
            let mut count = 0u32;
            for sy in 0..factor_y {
                for sx in 0..factor_x {
                    let offset =
                        ((row * factor_y + sy) * usize::from(sample_width) + col * factor_x + sx)
                            * channels;
                    let current = &samples[offset..offset + channels];
                    let previous = &self.temporal_samples[offset..offset + channels];
                    let delta = weighted_luma(current).abs_diff(weighted_luma(previous));
                    let chroma_delta = chroma_distance(current, previous);
                    total_delta += u32::from(delta);
                    max_delta = max_delta.max(delta);
                    total_chroma_delta += u32::from(chroma_delta);
                    max_chroma_delta = max_chroma_delta.max(chroma_delta);
                    count += 1;
                }
            }
            if max_delta <= 18 && total_delta <= count.saturating_mul(4) {
                tones[cell].glyph = self.temporal_glyphs[cell];
                if self.color_fit == ColorFit::TwoColor
                    && tones[cell].background.is_some()
                    && self.temporal_tones[cell].background.is_some()
                {
                    if max_chroma_delta <= 18 && total_chroma_delta <= count.saturating_mul(4) {
                        tones[cell].foreground = self.temporal_tones[cell].foreground;
                        tones[cell].background = self.temporal_tones[cell].background;
                    } else if self.temporal_color_fit_enabled && !gray && !tones[cell].braille {
                        if let Some((foreground, background)) = refit_temporal_cell_colors(
                            samples,
                            usize::from(sample_width),
                            channels,
                            alpha,
                            cell,
                            usize::from(self.cell_width),
                            factor_x,
                            factor_y,
                            tones[cell].glyph,
                            &self.glyphs,
                            self.glyph_fit,
                            self.color_reconstruction,
                            f32::from(self.ascii_readability) / 255.0,
                        ) {
                            tones[cell].foreground = foreground;
                            tones[cell].background = Some(background);
                            Self::apply_color_style(
                                self.color_style,
                                &self.glyphs,
                                &mut tones[cell..cell + 1],
                            );
                        }
                        self.temporal_tones[cell] = tones[cell];
                    } else {
                        // Keep the frame's freshly fitted colors when there is
                        // no compatible held-glyph refit path.
                        self.temporal_tones[cell] = tones[cell];
                    }
                }
            } else {
                self.temporal_glyphs[cell] = tones[cell].glyph;
                self.temporal_tones[cell] = tones[cell];
                for sy in 0..factor_y {
                    let start = ((row * factor_y + sy) * usize::from(sample_width)
                        + col * factor_x)
                        * channels;
                    let end = start + factor_x * channels;
                    self.temporal_samples[start..end].copy_from_slice(&samples[start..end]);
                }
            }
        }
    }

    pub fn apply_temporal_stability_to_prepared_with_gray(
        &mut self,
        samples: &[u8],
        sample_width: u16,
        sample_height: u16,
        alpha: bool,
        gray: bool,
    ) {
        let mut tones = std::mem::take(&mut self.tones);
        self.apply_temporal_stability_with_gray(
            samples,
            sample_width,
            sample_height,
            alpha,
            gray,
            &mut tones,
        );
        self.tones = tones;
    }

    pub fn set_color_grade(
        &mut self,
        exposure_ev: f32,
        saturation: f32,
        gamma: f32,
        transfer: crate::render::ColorTransfer,
        primaries: crate::render::ColorPrimaries,
    ) {
        self.exposure_ev = exposure_ev;
        self.saturation = saturation;
        self.gamma = gamma;
        self.color_transfer = transfer;
        self.color_primaries = primaries;
    }

    pub fn set_frame_rate(&mut self, fps: f64) {
        if fps.is_finite() && fps > 0.0 {
            self.frame_interval_seconds = (1.0 / fps) as f32;
        }
    }

    pub fn apply_color_grade_to_tones(&self, tones: &mut [ToneCell]) {
        crate::render::grade_tones_with_metadata(
            tones,
            self.exposure_ev,
            self.saturation,
            self.gamma,
            self.color_transfer,
            self.color_primaries,
        );
    }

    pub fn grade_prepared_tones(&mut self) {
        crate::render::grade_tones_with_metadata(
            &mut self.tones,
            self.exposure_ev,
            self.saturation,
            self.gamma,
            self.color_transfer,
            self.color_primaries,
        );
    }

    pub fn last_candidate_evaluations(&self) -> u64 {
        self.last_candidate_evaluations
    }

    pub fn last_fit_sample_terms(&self) -> u64 {
        self.last_fit_sample_terms
    }

    pub fn last_raster_cells_painted(&self) -> u64 {
        self.last_raster_cells_painted
    }

    pub fn last_raster_cleared_bytes(&self) -> u64 {
        self.last_raster_cleared_bytes
    }

    pub fn last_reused_cells(&self) -> u64 {
        self.last_reused_cells
    }

    /// Apply the selected profile to tones created outside this rasterizer,
    /// using the same cached glyph coverage used by raster output.
    pub fn apply_color_style_to_tones(&self, tones: &mut [ToneCell]) {
        Self::apply_color_style(self.color_style, &self.glyphs, tones);
    }

    fn apply_color_style(
        color_style: ColorStyle,
        glyphs: &[Option<GlyphMask>],
        tones: &mut [ToneCell],
    ) {
        if color_style == ColorStyle::Natural {
            return;
        }
        for tone in tones {
            let coverage = if tone.braille {
                (tone.glyph.count_ones() as f32 / 8.0).max(0.125)
            } else {
                glyphs[tone.glyph as usize]
                    .as_ref()
                    .map(|glyph| glyph.mean_coverage)
                    .unwrap_or(0.0)
            };
            tone.foreground = crate::render::vivid_foreground(tone.foreground, coverage);
        }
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
        let lumas = || {
            samples
                .chunks_exact(channels)
                .filter(|pixel| !alpha || pixel[3] != 0)
                .map(weighted_luma)
        };
        let (min_luma, max_luma) = match contrast {
            ContrastMode::Legacy => lumas().fold((255, 0), |(min, max), value| {
                (min.min(value), max.max(value))
            }),
            ContrastMode::Adaptive => {
                let mut histogram = [0usize; 256];
                let mut visible_count = 0;
                for value in lumas() {
                    histogram[usize::from(value)] += 1;
                    visible_count += 1;
                }
                self.exposure.update_with_interval(
                    &histogram,
                    visible_count,
                    self.frame_interval_seconds,
                )
            }
            ContrastMode::Stable | ContrastMode::None => (255, 0),
        };
        let stretch = (contrast == ContrastMode::Legacy || contrast == ContrastMode::Adaptive)
            && min_luma < max_luma;
        let luma_map = std::array::from_fn(|value| {
            let value = value as u8;
            let mapped = if stretch {
                (((f32::from(value) - f32::from(min_luma)) * 255.0
                    / f32::from(max_luma - min_luma))
                .clamp(0.0, 255.0)) as u8
            } else {
                value
            };
            if invert {
                255 - mapped
            } else {
                mapped
            }
        });
        let cell_count = usize::from(self.cell_width) * usize::from(self.cell_height);
        self.last_candidate_evaluations = 0;
        self.last_reused_cells = 0;
        let settings = MatchSettings {
            alpha,
            gray,
            invert,
            contrast,
            dither,
            sample_width,
            sample_height,
            glyph_search: self.glyph_search,
            glyph_fit: self.glyph_fit,
            color_fit: self.color_fit,
            color_reconstruction: self.color_reconstruction,
            ascii_readability: self.ascii_readability,
            color_style: self.color_style,
            braille_threshold: self.braille_threshold,
            quality: self.quality,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        };
        let cache_bytes = samples.len().checked_add(
            cell_count.saturating_mul(channels + 1 + std::mem::size_of::<FittedColors>()),
        );
        let cache_allowed = self.reuse_static
            && cache_bytes.is_some_and(|bytes| bytes <= MAX_STATIC_REUSE_CACHE_BYTES);
        let can_reuse = cache_allowed
            && self.reuse_settings == Some(settings)
            && self.reuse_charset == charset
            && self.reuse_luma_map == luma_map
            && self.reuse_samples.len() == samples.len();
        self.reuse_flags.resize(cell_count, false);
        self.candidate_counts.resize(cell_count, 0);
        self.fit_sample_term_counts.resize(cell_count, 0);
        if can_reuse {
            mark_exact_reuse_tiles(
                samples,
                &self.reuse_samples,
                expected_width,
                channels,
                usize::from(self.cell_width),
                usize::from(self.cell_height),
                factor_x,
                factor_y,
                &mut self.reuse_flags,
            );
        } else {
            self.reuse_flags.fill(false);
        }
        self.selected_cells.resize(cell_count, b' ');
        self.averaged_pixels.resize(cell_count * channels, 0);
        let glyphs = &self.glyphs;
        let color_fit = self.color_fit;
        let color_reconstruction = self.color_reconstruction;
        let ascii_readability = f32::from(self.ascii_readability) / 255.0;
        let color_style = self.color_style;
        let color_match = color_fit == ColorFit::TwoColor
            && !gray
            && !stretch
            && !invert
            && dither == Dither::None;
        self.temporal_color_fit_enabled = color_match;
        self.matched_colors.resize(cell_count, None);
        let reuse_flags = &self.reuse_flags;
        let reuse_cells = &self.reuse_cells;
        let reuse_pixels = &self.reuse_pixels;
        let reuse_matched_colors = &self.reuse_matched_colors;
        let candidate_counts = &mut self.candidate_counts;
        let fit_sample_term_counts = &mut self.fit_sample_term_counts;
        if cell_count * factor_x * factor_y >= 32_768 {
            self.selected_cells
                .par_iter_mut()
                .zip(self.averaged_pixels.par_chunks_mut(channels))
                .zip(self.matched_colors.par_iter_mut())
                .zip(candidate_counts.par_iter_mut())
                .zip(fit_sample_term_counts.par_iter_mut())
                .enumerate()
                .for_each(
                    |(
                        cell_index,
                        ((((glyph_out, color_out), fitted_out), count_out), terms_out),
                    )| {
                        if reuse_flags[cell_index] {
                            *glyph_out = reuse_cells[cell_index];
                            color_out.copy_from_slice(
                                &reuse_pixels[cell_index * channels..(cell_index + 1) * channels],
                            );
                            *fitted_out = reuse_matched_colors[cell_index];
                            *count_out = 0;
                            *terms_out = 0;
                        } else {
                            let (glyph, color, fitted_colors, candidates, sample_terms, _) =
                                fit_subcell_cell(
                                    samples,
                                    expected_width,
                                    channels,
                                    alpha,
                                    charset,
                                    glyphs,
                                    color_fit,
                                    color_style,
                                    color_match,
                                    self.glyph_search,
                                    self.glyph_fit,
                                    color_reconstruction,
                                    ascii_readability,
                                    cell_index,
                                    usize::from(self.cell_width),
                                    factor_x,
                                    factor_y,
                                    &luma_map,
                                    dither,
                                );
                            *glyph_out = glyph;
                            color_out.copy_from_slice(&color[..channels]);
                            *fitted_out = fitted_colors;
                            *count_out = candidates;
                            *terms_out = sample_terms;
                        }
                    },
                );
        } else {
            for (cell_index, (glyph_out, color_out)) in self
                .selected_cells
                .iter_mut()
                .zip(self.averaged_pixels.chunks_mut(channels))
                .enumerate()
            {
                if self.reuse_flags[cell_index] {
                    *glyph_out = self.reuse_cells[cell_index];
                    color_out.copy_from_slice(
                        &self.reuse_pixels[cell_index * channels..(cell_index + 1) * channels],
                    );
                    self.matched_colors[cell_index] = self.reuse_matched_colors[cell_index];
                    self.candidate_counts[cell_index] = 0;
                    self.fit_sample_term_counts[cell_index] = 0;
                } else {
                    let (glyph, color, fitted_colors, candidates, sample_terms, _) =
                        fit_subcell_cell(
                            samples,
                            expected_width,
                            channels,
                            alpha,
                            charset,
                            glyphs,
                            color_fit,
                            color_style,
                            color_match,
                            self.glyph_search,
                            self.glyph_fit,
                            color_reconstruction,
                            ascii_readability,
                            cell_index,
                            usize::from(self.cell_width),
                            factor_x,
                            factor_y,
                            &luma_map,
                            dither,
                        );
                    *glyph_out = glyph;
                    color_out.copy_from_slice(&color[..channels]);
                    self.matched_colors[cell_index] = fitted_colors;
                    self.candidate_counts[cell_index] = candidates;
                    self.fit_sample_term_counts[cell_index] = sample_terms;
                }
            }
        }
        self.last_candidate_evaluations = self.candidate_counts.iter().copied().sum();
        self.last_fit_sample_terms = self.fit_sample_term_counts.iter().copied().sum();
        self.last_reused_cells = self.reuse_flags.iter().filter(|&&reused| reused).count() as u64;
        if cache_allowed {
            self.reuse_samples.clear();
            self.reuse_samples.extend_from_slice(samples);
            self.reuse_cells.clear();
            self.reuse_cells.extend_from_slice(&self.selected_cells);
            self.reuse_pixels.clear();
            self.reuse_pixels.extend_from_slice(&self.averaged_pixels);
            self.reuse_matched_colors.clear();
            self.reuse_matched_colors
                .extend_from_slice(&self.matched_colors);
            self.reuse_settings = Some(settings);
            self.reuse_charset.clear();
            self.reuse_charset.extend_from_slice(charset);
            self.reuse_luma_map = luma_map;
        } else {
            self.reuse_settings = None;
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
        self.temporal_color_fit_enabled = false;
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
            (min_luma, max_luma) = self.exposure.update_with_interval(
                &histogram,
                visible_count,
                self.frame_interval_seconds,
            );
        }
        let mut braille_threshold = if self.braille_threshold == BrailleThreshold::Adaptive {
            otsu_threshold(&histogram, visible_count)
        } else {
            128
        };
        if (contrast == ContrastMode::Legacy || contrast == ContrastMode::Adaptive)
            && min_luma < max_luma
        {
            braille_threshold = ((f32::from(braille_threshold) - f32::from(min_luma)) * 255.0
                / f32::from(max_luma - min_luma))
            .clamp(0.0, 255.0) as u8;
        }
        if invert {
            braille_threshold = 255 - braille_threshold;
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
            let mut color_samples = [[0u8; 4]; 8];
            let mut lit_samples = [[0u8; 4]; 8];
            let mut dark_samples = [[0u8; 4]; 8];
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
                    luma = dither_quantize(luma, col * 2 + sx, row * 4 + sy, dither);
                    if luma >= braille_threshold {
                        mask |= braille_bit(sx, sy);
                        for ch in 0..3 {
                            lit_colors[ch] += u64::from(pixel[ch]);
                        }
                        lit_samples[lit_used][..3].copy_from_slice(&pixel[..3]);
                        lit_samples[lit_used][3] = if alpha { pixel[3] } else { 255 };
                        lit_used += 1;
                    } else {
                        for ch in 0..3 {
                            dark_colors[ch] += u64::from(pixel[ch]);
                        }
                        dark_samples[dark_used][..3].copy_from_slice(&pixel[..3]);
                        dark_samples[dark_used][3] = if alpha { pixel[3] } else { 255 };
                        dark_used += 1;
                    }
                    for ch in 0..3 {
                        colors[ch] += u64::from(pixel[ch]);
                    }
                    color_samples[used][..3].copy_from_slice(&pixel[..3]);
                    color_samples[used][3] = if alpha { pixel[3] } else { 255 };
                    used += 1;
                }
            }
            let average = if self.color_style == ColorStyle::Vivid {
                crate::render::average_linear_rgb(&color_samples[..used], alpha)
            } else if used == 0 {
                [0, 0, 0, 0]
            } else {
                [
                    (colors[0] / used as u64) as u8,
                    (colors[1] / used as u64) as u8,
                    (colors[2] / used as u64) as u8,
                    if alpha { 255 } else { 0 },
                ]
            };
            let mut foreground = if used == 0 {
                [0; 3]
            } else {
                [average[0], average[1], average[2]]
            };
            if gray && used > 0 {
                foreground = [weighted_luma(&foreground); 3];
            }
            let background = if self.color_fit == ColorFit::TwoColor {
                let mut lit = if self.color_style == ColorStyle::Vivid {
                    let averaged =
                        crate::render::average_linear_rgb(&lit_samples[..lit_used], alpha);
                    [averaged[0], averaged[1], averaged[2]]
                } else if lit_used > 0 {
                    lit_colors.map(|value| (value / lit_used as u64) as u8)
                } else {
                    [0; 3]
                };
                let mut dark = if self.color_style == ColorStyle::Vivid {
                    let averaged =
                        crate::render::average_linear_rgb(&dark_samples[..dark_used], alpha);
                    [averaged[0], averaged[1], averaged[2]]
                } else if dark_used > 0 {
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
        Self::apply_color_style(self.color_style, &self.glyphs, &mut self.tones);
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
                balanced_density: 0.0,
                detail_density: 0.0,
                balanced_coverage_sum: 0.0,
                balanced_coverage_square_sum: 0.0,
                detail_coverage_sum: 0.0,
                detail_coverage_square_sum: 0.0,
                balanced_nonzero: [0; 8],
                detail_nonzero: [0; 32],
                balanced_nonzero_count: 0,
                detail_nonzero_count: 0,
            },
        );
    }

    fn cache_tone_glyphs(&mut self, tones: &[ToneCell]) {
        let cell_width = usize::from(self.cell_width);
        let mut keys = std::mem::take(&mut self.glyph_keys);
        keys.clear();
        for (index, tone) in tones.iter().enumerate() {
            if tone.braille || tone.glyph == b' ' {
                continue;
            }
            let col = index % cell_width;
            let row = index / cell_width;
            let x0 = self.x_boundaries[col];
            let x1 = self.x_boundaries[col + 1];
            let y0 = self.y_boundaries[row];
            let y1 = self.y_boundaries[row + 1];
            let (Ok(width), Ok(height)) = (
                u16::try_from((x1 - x0).max(1)),
                u16::try_from((y1 - y0).max(1)),
            ) else {
                continue;
            };
            keys.push((tone.glyph, width, height));
        }
        keys.sort_unstable();
        keys.dedup();
        for &(glyph, width, height) in &keys {
            self.cache_native_glyph(glyph, usize::from(width), usize::from(height));
        }
        self.glyph_keys = keys;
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

    /// Move the completed RGB frame out so an encoder can own it without copying.
    pub fn take_rgb_buffer(&mut self) -> Vec<u8> {
        self.paint_state_valid = false;
        std::mem::take(&mut self.rgb)
    }

    pub fn rgb_buffer(&self) -> &[u8] {
        &self.rgb
    }

    /// Restore a recycled frame allocation after the previous frame is consumed.
    pub fn restore_rgb_buffer(&mut self, rgb: Vec<u8>) {
        self.rgb = rgb;
        self.paint_state_valid = false;
    }

    /// Paint an explicit finalized tone slice into the reusable RGB buffer.
    pub fn paint_tones(&mut self, tones: &[ToneCell]) -> Result<&[u8]> {
        self.paint_tones_mode(tones, true)?;
        Ok(&self.rgb)
    }

    fn paint_tones_mode(&mut self, tones: &[ToneCell], parallel: bool) -> Result<()> {
        let frame_bytes = usize::try_from(self.width)
            .ok()
            .and_then(|width| {
                usize::try_from(self.height)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .and_then(|pixels| pixels.checked_mul(3))
            .ok_or_else(|| anyhow::anyhow!("raster frame size overflow"))?;
        if self.rgb.len() != frame_bytes {
            self.rgb.resize(frame_bytes, 0);
        }
        let expected = usize::from(self.cell_width) * usize::from(self.cell_height);
        if tones.len() != expected {
            bail!("tone rasterizer received a mismatched cell count");
        }
        self.cache_tone_glyphs(tones);
        self.last_raster_cells_painted = 0;
        self.last_raster_cleared_bytes = 0;
        let pixel_width = self.width as usize;
        let cell_width = usize::from(self.cell_width);
        let cell_height = usize::from(self.cell_height);
        let (content_x, content_y, content_width, content_height) = self.content_rect;
        // A cell row is safe to paint independently only when every cell has
        // a non-empty, non-overlapping rectangle and the content rectangle is
        // wholly inside the canvas. Small or malformed rectangles retain the
        // original ordered painter below.
        let content_x = content_x as usize;
        let content_y = content_y as usize;
        let content_width = content_width as usize;
        let content_height = content_height as usize;
        let disjoint = content_width >= cell_width
            && content_height >= cell_height
            && content_x
                .checked_add(content_width)
                .is_some_and(|end| end <= pixel_width)
            && content_y
                .checked_add(content_height)
                .is_some_and(|end| end <= self.height as usize);
        let incremental = self.raster_paint == crate::render::RasterPaint::Optimized
            && self.paint_state_valid
            && disjoint
            && self.previous_tones.len() == tones.len();
        self.dirty_flags.resize(tones.len(), true);
        if incremental {
            for (index, tone) in tones.iter().enumerate() {
                self.dirty_flags[index] = self.previous_tones[index] != *tone;
            }
        } else {
            self.dirty_flags.fill(true);
            self.rgb.fill(0);
            self.last_raster_cleared_bytes = frame_bytes as u64;
        }
        self.last_raster_cells_painted = if incremental {
            self.dirty_flags.iter().filter(|&&dirty| dirty).count() as u64
        } else {
            tones.len() as u64
        };
        if incremental {
            let mut cleared = 0u64;
            for row in 0..cell_height {
                let cell_h = self.y_boundaries[row + 1] - self.y_boundaries[row];
                for col in 0..cell_width {
                    if self.dirty_flags[row * cell_width + col] {
                        let cell_w = self.x_boundaries[col + 1] - self.x_boundaries[col];
                        cleared = cleared.saturating_add((cell_w * cell_h * 3) as u64);
                    }
                }
            }
            self.last_raster_cleared_bytes = cleared;
        }
        if parallel
            && disjoint
            && cell_width >= 8
            && cell_height >= 8
            && content_width.saturating_mul(content_height) >= MIN_PARALLEL_PAINT_PIXELS
        {
            let row_boundaries = &self.y_boundaries;
            if row_boundaries.windows(2).all(|pair| pair[0] < pair[1]) {
                let bytes_per_row = pixel_width * 3;
                let mut remaining = self.rgb.as_mut_slice();
                let (_, content_and_tail) = remaining.split_at_mut(content_y * bytes_per_row);
                remaining = content_and_tail;
                let mut bands = Vec::with_capacity(cell_height);
                for bounds in row_boundaries.windows(2) {
                    let length = (bounds[1] - bounds[0]) * bytes_per_row;
                    let (band, tail) = remaining.split_at_mut(length);
                    bands.push(band);
                    remaining = tail;
                }
                let native_glyphs = &self.native_glyphs;
                let glyphs = &self.glyphs;
                let x_boundaries = &self.x_boundaries;
                let dirty_flags = &self.dirty_flags;
                bands.into_par_iter().enumerate().for_each(|(row, band)| {
                    let y0 = row_boundaries[row];
                    let y1 = row_boundaries[row + 1];
                    for col in 0..cell_width {
                        let index = row * cell_width + col;
                        if incremental && !dirty_flags[index] {
                            continue;
                        }
                        let tone = &tones[index];
                        let x0 = x_boundaries[col];
                        let x1 = x_boundaries[col + 1];
                        let cell_w = (x1 - x0).max(1);
                        let cell_h = y1 - y0;
                        if incremental {
                            for py in 0..cell_h {
                                let start = py * pixel_width * 3 + x0 * 3;
                                band[start..start + cell_w * 3].fill(0);
                            }
                        }
                        if !tone.braille && tone.glyph == b' ' && tone.background.is_none() {
                            continue;
                        }
                        let native = (!tone.braille)
                            .then(|| native_glyphs.get(&(tone.glyph, cell_w as u16, cell_h as u16)))
                            .flatten();
                        let logical = (!tone.braille)
                            .then(|| glyphs[tone.glyph as usize].as_ref())
                            .flatten();
                        paint_cell_band(
                            band,
                            pixel_width,
                            x0,
                            cell_w,
                            cell_h,
                            tone,
                            native,
                            logical,
                        );
                    }
                });
                self.update_paint_state(tones, incremental, disjoint);
                return Ok(());
            }
        }
        for (index, tone) in tones.iter().enumerate() {
            if incremental && !self.dirty_flags[index] {
                continue;
            }
            if !tone.braille && tone.glyph == b' ' && tone.background.is_none() {
                if incremental {
                    let col = index % cell_width;
                    let row = index / cell_width;
                    let x0 = self.x_boundaries[col];
                    let x1 = self.x_boundaries[col + 1];
                    let y0 = self.y_boundaries[row];
                    let y1 = self.y_boundaries[row + 1];
                    for py in y0..y1 {
                        let start = (py * pixel_width + x0) * 3;
                        self.rgb[start..start + (x1 - x0) * 3].fill(0);
                    }
                }
                continue;
            }
            let col = index % cell_width;
            let row = index / cell_width;
            let (x0, x1, y0, y1) = if disjoint {
                (
                    self.x_boundaries[col],
                    self.x_boundaries[col + 1],
                    self.y_boundaries[row],
                    self.y_boundaries[row + 1],
                )
            } else {
                (
                    content_x + col * content_width / cell_width,
                    content_x + (col + 1) * content_width / cell_width,
                    content_y + row * content_height / cell_height,
                    content_y + (row + 1) * content_height / cell_height,
                )
            };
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
            if disjoint {
                let band = &mut self.rgb[y0 * pixel_width * 3..y1 * pixel_width * 3];
                if incremental {
                    for py in 0..cell_h {
                        let start = py * pixel_width * 3 + x0 * 3;
                        band[start..start + cell_w * 3].fill(0);
                    }
                }
                paint_cell_band(band, pixel_width, x0, cell_w, cell_h, tone, native, logical);
                continue;
            }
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
        self.update_paint_state(tones, incremental, disjoint);
        Ok(())
    }

    fn update_paint_state(&mut self, tones: &[ToneCell], incremental: bool, disjoint: bool) {
        if self.raster_paint == crate::render::RasterPaint::Reference || !disjoint {
            self.previous_tones.clear();
            self.paint_state_valid = false;
            return;
        }
        if incremental && self.previous_tones.len() == tones.len() {
            for (index, tone) in tones.iter().enumerate() {
                if self.dirty_flags[index] {
                    self.previous_tones[index] = *tone;
                }
            }
        } else {
            self.previous_tones.clear();
            self.previous_tones.extend_from_slice(tones);
        }
        self.paint_state_valid = true;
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
        let mut tones = std::mem::take(&mut self.tones);
        Self::apply_color_style(self.color_style, &self.glyphs, &mut tones);
        self.apply_temporal_stability_with_gray(
            cell_pixels,
            self.cell_width,
            self.cell_height,
            alpha,
            gray,
            &mut tones,
        );
        self.apply_color_grade_to_tones(&mut tones);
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
        self.temporal_color_fit_enabled = false;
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
        Self::apply_color_style(self.color_style, &self.glyphs, &mut self.tones);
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

#[allow(clippy::too_many_arguments)]
fn paint_cell_band(
    band: &mut [u8],
    pixel_width: usize,
    x0: usize,
    cell_w: usize,
    cell_h: usize,
    tone: &ToneCell,
    native: Option<&GlyphMask>,
    logical: Option<&GlyphMask>,
) {
    let linear = tone.braille
        || tone.background.is_some()
        || (cell_w <= CELL_PIXEL_WIDTH as usize && cell_h <= CELL_PIXEL_HEIGHT as usize);
    if let Some(native) = native.filter(|_| tone.background.is_none()) {
        // The canvas starts black and disjoint cells never overwrite each other.
        // Outside the glyph mask there is no foreground coverage to paint.
        let left = native.x.clamp(0, cell_w as isize);
        let right = (native.x + native.width as isize).clamp(0, cell_w as isize);
        let top = native.y.clamp(0, cell_h as isize);
        let bottom = (native.y + native.height as isize).clamp(0, cell_h as isize);
        let width = (right - left) as usize;
        if width == 0 {
            return;
        }
        for y in top..bottom {
            let source = (y - native.y) as usize * native.width;
            let source_left = source + (left - native.x) as usize;
            let offset = (y as usize * pixel_width + x0 + left as usize) * 3;
            for (pixel, &coverage) in band[offset..offset + width * 3]
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(&native.coverage[source_left..source_left + width])
            {
                if coverage != 0 {
                    paint_pixel(pixel, tone.foreground, None, coverage, linear);
                }
            }
        }
        return;
    }
    for py in 0..cell_h {
        for px in 0..cell_w {
            let coverage = if tone.braille {
                let cx = px * CELL_PIXEL_WIDTH as usize / cell_w;
                let cy = py * CELL_PIXEL_HEIGHT as usize / cell_h;
                braille_coverage(tone.glyph, cx, cy)
            } else if let Some(native) = native {
                let gx = px as isize - native.x;
                let gy = py as isize - native.y;
                if gx >= 0 && gy >= 0 && gx < native.width as isize && gy < native.height as isize {
                    native.coverage[gy as usize * native.width + gx as usize]
                } else {
                    0
                }
            } else if let Some(logical) = logical {
                FontRasterizer::scaled_logical_coverage(logical, px, py, cell_w, cell_h)
            } else {
                0
            };
            let offset = (py * pixel_width + x0 + px) * 3;
            paint_pixel(
                &mut band[offset..offset + 3],
                tone.foreground,
                tone.background,
                coverage,
                linear,
            );
        }
    }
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

fn chroma_distance(current: &[u8], previous: &[u8]) -> u8 {
    let cb = |pixel: &[u8]| {
        128.0 - 0.168_736 * f32::from(pixel[0]) - 0.331_264 * f32::from(pixel[1])
            + 0.5 * f32::from(pixel[2])
    };
    let cr = |pixel: &[u8]| {
        128.0 + 0.5 * f32::from(pixel[0])
            - 0.418_688 * f32::from(pixel[1])
            - 0.081_312 * f32::from(pixel[2])
    };
    (cb(current) - cb(previous))
        .abs()
        .max((cr(current) - cr(previous)).abs())
        .round()
        .clamp(0.0, 255.0) as u8
}

#[allow(clippy::too_many_arguments)]
fn refit_temporal_cell_colors(
    samples: &[u8],
    sample_width: usize,
    channels: usize,
    alpha: bool,
    cell_index: usize,
    cell_width: usize,
    factor_x: usize,
    factor_y: usize,
    glyph: u8,
    glyphs: &[Option<GlyphMask>],
    glyph_fit: GlyphFit,
    reconstruction: ColorReconstruction,
    ascii_readability: f32,
) -> Option<([u8; 3], [u8; 3])> {
    let mask = glyphs.get(usize::from(glyph))?.as_ref()?;
    let col = cell_index % cell_width;
    let row = cell_index / cell_width;
    let count = factor_x.checked_mul(factor_y)?;
    if count == 0 || count > 32 {
        return None;
    }
    let mut source = [[0.0f32; 3]; 32];
    let mut source_sums = [0.0f32; 3];
    let mut weights = [0.0f32; 32];
    let mut valid = [false; 32];
    let mut total_weight = 0.0f32;
    for sy in 0..factor_y {
        for sx in 0..factor_x {
            let index = sy * factor_x + sx;
            let offset = ((row * factor_y + sy) * sample_width + col * factor_x + sx) * channels;
            let pixel = samples.get(offset..offset + channels)?;
            let weight = if alpha {
                f32::from(pixel[3]) / 255.0
            } else {
                1.0
            };
            if weight <= f32::EPSILON {
                continue;
            }
            for channel in 0..3 {
                let unpremultiplied = if alpha {
                    (f32::from(pixel[channel]) / weight)
                        .round()
                        .clamp(0.0, 255.0) as u8
                } else {
                    pixel[channel]
                };
                source[index][channel] = srgb_to_linear(unpremultiplied);
                source_sums[channel] += source[index][channel] * weight;
            }
            weights[index] = weight;
            valid[index] = true;
            total_weight += weight;
        }
    }
    if total_weight <= f32::EPSILON {
        return None;
    }
    let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
    let nonzero = match (factor_x, factor_y) {
        (2, 4) => &mask.balanced_nonzero[..mask.balanced_nonzero_count],
        (4, 8) => &mask.detail_nonzero[..mask.detail_nonzero_count],
        _ => &[],
    };
    let fit = fit_linear_colors(
        &coverage,
        &source,
        &source_sums,
        &weights,
        &valid,
        count,
        total_weight,
        (!alpha).then(|| glyph_coverage_stats(mask, factor_x, factor_y)),
        glyph_fit,
        nonzero,
        f32::INFINITY,
    );
    if !fit.error.is_finite() {
        return None;
    }
    let (foreground, background) = reconstruct_fit_pair(
        glyph,
        glyphs,
        fit.foreground,
        fit.background,
        &source_sums,
        count,
        reconstruction,
        ascii_readability,
    );
    Some((
        foreground.map(linear_to_srgb),
        background.map(linear_to_srgb),
    ))
}

#[allow(clippy::too_many_arguments)]
fn cell_samples_equal(
    samples: &[u8],
    cached: &[u8],
    cell_index: usize,
    sample_width: usize,
    channels: usize,
    cell_width: usize,
    factor_x: usize,
    factor_y: usize,
) -> bool {
    let col = cell_index % cell_width;
    let row = cell_index / cell_width;
    let row_bytes = factor_x * channels;
    (0..factor_y).all(|sy| {
        let start = ((row * factor_y + sy) * sample_width + col * factor_x) * channels;
        samples[start..start + row_bytes] == cached[start..start + row_bytes]
    })
}

#[allow(clippy::too_many_arguments)]
fn mark_exact_reuse_tiles(
    samples: &[u8],
    cached: &[u8],
    sample_width: usize,
    channels: usize,
    cell_width: usize,
    cell_height: usize,
    factor_x: usize,
    factor_y: usize,
    reuse_flags: &mut [bool],
) {
    const TILE_WIDTH: usize = 4;
    const TILE_HEIGHT: usize = 4;
    reuse_flags.fill(false);
    for tile_y in (0..cell_height).step_by(TILE_HEIGHT) {
        let tile_height = (cell_height - tile_y).min(TILE_HEIGHT);
        for tile_x in (0..cell_width).step_by(TILE_WIDTH) {
            let tile_width = (cell_width - tile_x).min(TILE_WIDTH);
            let row_bytes = tile_width * factor_x * channels;
            let tile_matches = (0..tile_height * factor_y).all(|sample_y| {
                let offset =
                    ((tile_y * factor_y + sample_y) * sample_width + tile_x * factor_x) * channels;
                samples[offset..offset + row_bytes] == cached[offset..offset + row_bytes]
            });
            for cell_y in tile_y..tile_y + tile_height {
                for cell_x in tile_x..tile_x + tile_width {
                    let cell = cell_y * cell_width + cell_x;
                    reuse_flags[cell] = tile_matches
                        || cell_samples_equal(
                            samples,
                            cached,
                            cell,
                            sample_width,
                            channels,
                            cell_width,
                            factor_x,
                            factor_y,
                        );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fit_subcell_cell(
    samples: &[u8],
    sample_width: usize,
    channels: usize,
    alpha: bool,
    charset: &[u8],
    glyphs: &[Option<GlyphMask>],
    color_fit: ColorFit,
    color_style: ColorStyle,
    color_match: bool,
    glyph_search: GlyphSearch,
    glyph_fit: GlyphFit,
    color_reconstruction: ColorReconstruction,
    ascii_readability: f32,
    cell_index: usize,
    cell_width: usize,
    factor_x: usize,
    factor_y: usize,
    luma_map: &[u8; 256],
    dither: Dither,
) -> (u8, [u8; 4], FittedColors, u64, u64, f32) {
    let mut luma = [0.0f32; 32];
    let mut valid = [false; 32];
    let mut color = [0u8; 4];
    let col = cell_index % cell_width;
    let row = cell_index / cell_width;
    let mut color_samples = [[0u8; 4]; 32];
    let mut source = [[0.0f32; 3]; 32];
    let mut source_sums = [0.0f32; 3];
    let mut sample_weights = [0.0f32; 32];
    let mut total_weight = 0.0f32;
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
            color_samples[index][..3].copy_from_slice(&pixel[..3]);
            color_samples[index][3] = if alpha { pixel[3] } else { 255 };
            let weight = if alpha {
                f32::from(pixel[3]) / 255.0
            } else {
                1.0
            };
            sample_weights[index] = weight;
            total_weight += weight;
            if color_match {
                for channel in 0..3 {
                    let unpremultiplied = if alpha {
                        (f32::from(pixel[channel]) / weight.max(f32::EPSILON))
                            .round()
                            .clamp(0.0, 255.0) as u8
                    } else {
                        pixel[channel]
                    };
                    source[index][channel] = srgb_to_linear(unpremultiplied);
                    source_sums[channel] += source[index][channel] * weight;
                }
            }
            let mut value = luma_map[usize::from(weighted_luma(pixel))];
            value = dither_quantize(value, col * factor_x + sx, row * factor_y + sy, dither);
            luma_sum += u64::from(value);
            luma[index] = f32::from(value) / 255.0;
            valid[index] = true;
            used += 1;
        }
    }
    if used == 0 {
        return (b' ', color, None, 0, 0, 0.0);
    }
    if color_style == ColorStyle::Vivid {
        let averaged =
            crate::render::average_linear_rgb(&color_samples[..factor_x * factor_y], alpha);
        color[..channels].copy_from_slice(&averaged[..channels]);
    } else {
        for ch in 0..3 {
            color[ch] = (sums[ch] / used as u64) as u8;
        }
        if alpha {
            color[3] = 255;
        }
    }

    if color_fit == ColorFit::Foreground {
        let value = (luma_sum / used as u64) as usize;
        let target_index = value * (charset.len() - 1) / 255;
        let original = charset[target_index];
        let glyph = if factor_x == 2
            && factor_y == 4
            && charset == b" .:-=+*#%@"
            && dither == Dither::None
            && used == factor_x * factor_y
        {
            balanced_edge_glyph(glyphs, &luma, target_index).unwrap_or(original)
        } else {
            original
        };
        return (glyph, color, None, 0, 0, 0.0);
    }

    if color_match {
        let first = (0..factor_x * factor_y)
            .find(|&index| valid[index])
            .unwrap_or(0);
        let flat = (0..factor_x * factor_y).all(|index| {
            !valid[index]
                || (0..3)
                    .all(|channel| (source[index][channel] - source[first][channel]).abs() < 1e-6)
        });
        if flat {
            // A flat color fits every glyph with identical foreground and
            // background. Count the candidates covered by that exact shortcut
            // without repeating the per-sample regression for each glyph.
            let candidate_evaluations = if glyph_search == GlyphSearch::Adaptive {
                adaptive_shortlist(charset, glyphs, &luma, &valid, factor_x, factor_y).1 as u64
            } else {
                charset
                    .iter()
                    .filter(|&&character| glyphs[character as usize].is_some())
                    .count() as u64
            };
            let fitted_color = if alpha {
                source_sums.map(|sum| linear_to_srgb(sum / total_weight.max(f32::EPSILON)))
            } else {
                [color[0], color[1], color[2]]
            };
            return (
                charset[0],
                color,
                Some((fitted_color, fitted_color)),
                candidate_evaluations,
                0,
                0.0,
            );
        }

        let mut best = (f32::INFINITY, b' ', [0.0; 3], [0.0; 3]);
        let (shortlist, shortlist_len) = if glyph_search == GlyphSearch::Adaptive {
            adaptive_shortlist(charset, glyphs, &luma, &valid, factor_x, factor_y)
        } else {
            ([0; 16], 0)
        };
        let mut candidate_evaluations = 0u64;
        let mut fit_sample_terms = 0u64;
        let candidates: &[u8] = if glyph_search == GlyphSearch::Adaptive {
            &shortlist[..shortlist_len]
        } else {
            charset
        };
        for &character in candidates {
            let Some(mask) = glyphs[character as usize].as_ref() else {
                continue;
            };
            let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
            let nonzero = match (factor_x, factor_y) {
                (2, 4) => &mask.balanced_nonzero[..mask.balanced_nonzero_count],
                (4, 8) => &mask.detail_nonzero[..mask.detail_nonzero_count],
                _ => &[],
            };
            candidate_evaluations += 1;
            let fit = fit_linear_colors(
                &coverage,
                &source,
                &source_sums,
                &sample_weights,
                &valid,
                factor_x * factor_y,
                total_weight,
                (!alpha).then(|| glyph_coverage_stats(mask, factor_x, factor_y)),
                glyph_fit,
                nonzero,
                best.0,
            );
            fit_sample_terms = fit_sample_terms.saturating_add(fit.sample_terms);
            if fit.error < best.0 {
                best = (fit.error, character, fit.foreground, fit.background);
            }
        }
        if best.0.is_finite() {
            let (foreground, background) = reconstruct_fit_pair(
                best.1,
                glyphs,
                best.2,
                best.3,
                &source_sums,
                factor_x * factor_y,
                color_reconstruction,
                ascii_readability,
            );
            return (
                best.1,
                color,
                Some((
                    foreground.map(linear_to_srgb),
                    background.map(linear_to_srgb),
                )),
                candidate_evaluations,
                fit_sample_terms,
                best.0,
            );
        }
        if glyph_search == GlyphSearch::Adaptive {
            for &character in charset {
                if shortlist[..shortlist_len].contains(&character) {
                    continue;
                }
                let Some(mask) = glyphs[character as usize].as_ref() else {
                    continue;
                };
                let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
                let nonzero = match (factor_x, factor_y) {
                    (2, 4) => &mask.balanced_nonzero[..mask.balanced_nonzero_count],
                    (4, 8) => &mask.detail_nonzero[..mask.detail_nonzero_count],
                    _ => &[],
                };
                candidate_evaluations += 1;
                let fit = fit_linear_colors(
                    &coverage,
                    &source,
                    &source_sums,
                    &sample_weights,
                    &valid,
                    factor_x * factor_y,
                    total_weight,
                    (!alpha).then(|| glyph_coverage_stats(mask, factor_x, factor_y)),
                    glyph_fit,
                    nonzero,
                    best.0,
                );
                fit_sample_terms = fit_sample_terms.saturating_add(fit.sample_terms);
                if fit.error < best.0 {
                    best = (fit.error, character, fit.foreground, fit.background);
                }
            }
            if best.0.is_finite() {
                let (foreground, background) = reconstruct_fit_pair(
                    best.1,
                    glyphs,
                    best.2,
                    best.3,
                    &source_sums,
                    factor_x * factor_y,
                    color_reconstruction,
                    ascii_readability,
                );
                return (
                    best.1,
                    color,
                    Some((
                        foreground.map(linear_to_srgb),
                        background.map(linear_to_srgb),
                    )),
                    candidate_evaluations,
                    fit_sample_terms,
                    best.0,
                );
            }
        }
    }

    let mut best = (f32::INFINITY, b' ');
    let (shortlist, shortlist_len) = if glyph_search == GlyphSearch::Adaptive {
        adaptive_shortlist(charset, glyphs, &luma, &valid, factor_x, factor_y)
    } else {
        ([0; 16], 0)
    };
    let mut candidate_evaluations = 0u64;
    let candidates: &[u8] = if glyph_search == GlyphSearch::Adaptive {
        &shortlist[..shortlist_len]
    } else {
        charset
    };
    for &character in candidates {
        let Some(mask) = glyphs[character as usize].as_ref() else {
            continue;
        };
        let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
        candidate_evaluations += 1;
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
    if !best.0.is_finite() && glyph_search == GlyphSearch::Adaptive {
        for &character in charset {
            if shortlist[..shortlist_len].contains(&character) {
                continue;
            }
            let Some(mask) = glyphs[character as usize].as_ref() else {
                continue;
            };
            let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
            candidate_evaluations += 1;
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
    }
    (best.1, color, None, candidate_evaluations, 0, best.0)
}

fn adaptive_shortlist(
    charset: &[u8],
    glyphs: &[Option<GlyphMask>],
    luma: &[f32; 32],
    valid: &[bool; 32],
    factor_x: usize,
    factor_y: usize,
) -> ([u8; 16], usize) {
    let mut shortlist = [(f32::INFINITY, 0u8); 16];
    let mut used = 0usize;
    let count = factor_x * factor_y;
    let target_density = (1.0
        - (0..count)
            .filter(|&index| valid[index])
            .map(|index| luma[index])
            .sum::<f32>()
            / valid[..count].iter().filter(|&&value| value).count().max(1) as f32)
        .clamp(0.0, 1.0);
    let mut target_horizontal = 0.0;
    let mut target_vertical = 0.0;
    let mut horizontal_count = 0usize;
    let mut vertical_count = 0usize;
    for y in 0..factor_y {
        for x in 0..factor_x {
            let index = y * factor_x + x;
            if x + 1 < factor_x && valid[index] && valid[index + 1] {
                target_horizontal += (luma[index] - luma[index + 1]).abs();
                horizontal_count += 1;
            }
            if y + 1 < factor_y && valid[index] && valid[index + factor_x] {
                target_vertical += (luma[index] - luma[index + factor_x]).abs();
                vertical_count += 1;
            }
        }
    }
    target_horizontal /= horizontal_count.max(1) as f32;
    target_vertical /= vertical_count.max(1) as f32;

    for &character in charset {
        let Some(mask) = glyphs[character as usize].as_ref() else {
            continue;
        };
        let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
        let density = match (factor_x, factor_y) {
            (2, 4) => mask.balanced_density,
            (4, 8) => mask.detail_density,
            _ => coverage[..count].iter().sum::<f32>() / count as f32,
        };
        let mut glyph_horizontal = 0.0;
        let mut glyph_vertical = 0.0;
        let mut h_count = 0usize;
        let mut v_count = 0usize;
        for y in 0..factor_y {
            for x in 0..factor_x {
                let index = y * factor_x + x;
                if x + 1 < factor_x {
                    glyph_horizontal += (coverage[index] - coverage[index + 1]).abs();
                    h_count += 1;
                }
                if y + 1 < factor_y {
                    glyph_vertical += (coverage[index] - coverage[index + factor_x]).abs();
                    v_count += 1;
                }
            }
        }
        glyph_horizontal /= h_count.max(1) as f32;
        glyph_vertical /= v_count.max(1) as f32;
        let score = (density - target_density).abs()
            + 0.35 * (glyph_horizontal - target_horizontal).abs()
            + 0.35 * (glyph_vertical - target_vertical).abs();
        let position = shortlist[..used]
            .iter()
            .position(|(best, _)| score < *best)
            .unwrap_or(used);
        if position < shortlist.len() {
            let new_used = (used + 1).min(shortlist.len());
            shortlist.copy_within(position..new_used.saturating_sub(1), position + 1);
            shortlist[position] = (score, character);
            used = new_used;
        }
    }
    let mut chars = [0; 16];
    for (out, (_, character)) in chars.iter_mut().zip(shortlist.iter()).take(used) {
        *out = *character;
    }
    (chars, used)
}

fn balanced_edge_glyph(
    glyphs: &[Option<GlyphMask>],
    luma: &[f32; 32],
    target_index: usize,
) -> Option<u8> {
    const RAMP: &[u8] = b" .:-=+*#%@";
    const GRID_WIDTH: usize = 2;
    const GRID_HEIGHT: usize = 4;
    const EDGE_THRESHOLD: f32 = 0.12;
    const DENSITY_LIMIT: f32 = 0.035;
    const MATERIAL_IMPROVEMENT: f32 = 0.80;

    let horizontal = (0..GRID_HEIGHT)
        .map(|y| (luma[y * 2] - luma[y * 2 + 1]).abs())
        .sum::<f32>()
        / GRID_HEIGHT as f32;
    let vertical = (0..GRID_HEIGHT - 1)
        .flat_map(|y| (0..GRID_WIDTH).map(move |x| (y, x)))
        .map(|(y, x)| (luma[y * 2 + x] - luma[(y + 1) * 2 + x]).abs())
        .sum::<f32>()
        / ((GRID_HEIGHT - 1) * GRID_WIDTH) as f32;
    let (source_axis, edge_strength) = if horizontal >= vertical * 1.7 {
        (0, horizontal)
    } else if vertical >= horizontal * 1.7 {
        (1, vertical)
    } else {
        return None;
    };
    if edge_strength < EDGE_THRESHOLD {
        return None;
    }

    let original = RAMP[target_index];
    let original_mask = glyphs[original as usize].as_ref()?;
    let original_coverage = glyph_coverage_grid(original_mask, GRID_WIDTH, GRID_HEIGHT);
    let original_density = original_coverage.iter().sum::<f32>() / 8.0;
    let score = |coverage: &[f32; 32]| {
        let dot = (0..8)
            .map(|index| coverage[index] * luma[index])
            .sum::<f32>();
        let norm = coverage[..8].iter().map(|value| value * value).sum::<f32>();
        let foreground = if norm > f32::EPSILON {
            (dot / norm).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let error = (0..8)
            .map(|index| (luma[index] - foreground * coverage[index]).powi(2))
            .sum::<f32>()
            / 8.0;
        let density = coverage[..8].iter().sum::<f32>() / 8.0;
        let target = luma[..8].iter().sum::<f32>() / 8.0;
        error + 0.2 * (density - target).powi(2)
    };
    let original_score = score(&original_coverage);
    let first = target_index.saturating_sub(2);
    let last = (target_index + 2).min(RAMP.len() - 1);
    let mut best: Option<(f32, u8)> = None;
    for &character in &RAMP[first..=last] {
        if character == original {
            continue;
        }
        let Some(mask) = glyphs[character as usize].as_ref() else {
            continue;
        };
        let coverage = glyph_coverage_grid(mask, GRID_WIDTH, GRID_HEIGHT);
        let density = coverage[..8].iter().sum::<f32>() / 8.0;
        if (density - original_density).abs() > DENSITY_LIMIT {
            continue;
        }
        let shape_horizontal = (0..GRID_HEIGHT)
            .map(|y| (coverage[y * 2] - coverage[y * 2 + 1]).abs())
            .sum::<f32>()
            / GRID_HEIGHT as f32;
        let shape_vertical = (0..GRID_HEIGHT - 1)
            .flat_map(|y| (0..GRID_WIDTH).map(move |x| (y, x)))
            .map(|(y, x)| (coverage[y * 2 + x] - coverage[(y + 1) * 2 + x]).abs())
            .sum::<f32>()
            / ((GRID_HEIGHT - 1) * GRID_WIDTH) as f32;
        let oriented = if source_axis == 0 {
            shape_horizontal >= shape_vertical * 1.2
        } else {
            shape_vertical >= shape_horizontal * 1.2
        };
        if !oriented {
            continue;
        }
        let candidate_score = score(&coverage);
        if candidate_score < original_score * MATERIAL_IMPROVEMENT
            && best.is_none_or(|(best_score, _)| candidate_score < best_score)
        {
            best = Some((candidate_score, character));
        }
    }
    best.map(|(_, character)| character)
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

fn glyph_coverage_stats(mask: &GlyphMask, factor_x: usize, factor_y: usize) -> (f32, f32) {
    match (factor_x, factor_y) {
        (2, 4) => (
            mask.balanced_coverage_sum,
            mask.balanced_coverage_square_sum,
        ),
        (4, 8) => (mask.detail_coverage_sum, mask.detail_coverage_square_sum),
        _ => {
            let coverage = glyph_coverage_grid(mask, factor_x, factor_y);
            let count = factor_x * factor_y;
            let sum = coverage[..count].iter().sum();
            let square_sum = coverage[..count].iter().map(|value| value * value).sum();
            (sum, square_sum)
        }
    }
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

#[derive(Clone, Copy)]
struct LinearColorFit {
    foreground: [f32; 3],
    background: [f32; 3],
    error: f32,
    sample_terms: u64,
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_fit_pair(
    glyph: u8,
    glyphs: &[Option<GlyphMask>],
    foreground: [f32; 3],
    background: [f32; 3],
    source_sums: &[f32; 3],
    source_count: usize,
    reconstruction: ColorReconstruction,
    ascii_readability: f32,
) -> ([f32; 3], [f32; 3]) {
    if reconstruction == ColorReconstruction::Legacy || source_count == 0 {
        return (foreground, background);
    }
    let Some(mask) = glyphs[glyph as usize].as_ref() else {
        return (foreground, background);
    };
    let coverage = mask.mean_coverage.clamp(0.0, 1.0);
    if !(1e-4..=1.0 - 1e-4).contains(&coverage) {
        return (foreground, background);
    }
    let source_mean = source_sums.map(|sum| sum / source_count as f32);
    // The fitted foreground/background difference is the local contrast
    // estimate and chroma direction. Recenter it on the true cached glyph
    // coverage so boosting contrast does not drift the cell's mean color.
    let contrast: [f32; 3] =
        std::array::from_fn(|channel| foreground[channel] - background[channel]);
    let readability = ascii_readability.clamp(0.0, 1.0);
    let requested_scale = 1.0 + 0.6 * readability;
    let mut scale = requested_scale;
    for channel in 0..3 {
        let fg_offset = (1.0 - coverage) * contrast[channel];
        let bg_offset = -coverage * contrast[channel];
        for offset in [fg_offset, bg_offset] {
            if offset > 0.0 {
                scale = scale.min((1.0 - source_mean[channel]) / offset);
            } else if offset < 0.0 {
                scale = scale.min(source_mean[channel] / -offset);
            }
        }
    }
    scale = scale.max(0.0);
    let adjusted_foreground = std::array::from_fn(|channel| {
        source_mean[channel] + (1.0 - coverage) * contrast[channel] * scale
    });
    let adjusted_background =
        std::array::from_fn(|channel| source_mean[channel] - coverage * contrast[channel] * scale);
    (adjusted_foreground, adjusted_background)
}

#[allow(clippy::too_many_arguments)]
fn fit_linear_colors(
    coverage: &[f32; 32],
    source: &[[f32; 3]; 32],
    source_sums: &[f32; 3],
    sample_weights: &[f32; 32],
    valid: &[bool; 32],
    count: usize,
    total_weight: f32,
    opaque_coverage_stats: Option<(f32, f32)>,
    glyph_fit: GlyphFit,
    nonzero_indices: &[u8],
    best_error: f32,
) -> LinearColorFit {
    let mut sample_terms = 0u64;
    let (sum_c, sum_cc, used) = if let Some((sum_c, sum_cc)) = opaque_coverage_stats {
        (sum_c, sum_cc, count as f32)
    } else {
        let mut sum_c = 0.0;
        let mut sum_cc = 0.0;
        for index in 0..count {
            if valid[index] {
                sample_terms += 1;
                let weight = sample_weights[index];
                sum_c += coverage[index] * weight;
                sum_cc += coverage[index] * coverage[index] * weight;
            }
        }
        (sum_c, sum_cc, total_weight)
    };
    let determinant = used * sum_cc - sum_c * sum_c;
    let mut foreground = [0.0; 3];
    let mut background = [0.0; 3];
    for channel in 0..3 {
        let (fg, bg) = if determinant > 1e-6 {
            let mut sum_cy = 0.0;
            if glyph_fit == GlyphFit::Optimized {
                // Cached sparse coverage omits exact zero additions without
                // changing the f32 accumulation result.
                if nonzero_indices.is_empty() {
                    for index in 0..count {
                        if valid[index] && coverage[index] != 0.0 {
                            sample_terms += 1;
                            sum_cy +=
                                coverage[index] * source[index][channel] * sample_weights[index];
                        }
                    }
                } else {
                    for &index in nonzero_indices {
                        let index = usize::from(index);
                        if valid[index] {
                            sample_terms += 1;
                            sum_cy +=
                                coverage[index] * source[index][channel] * sample_weights[index];
                        }
                    }
                }
            } else {
                for index in 0..count {
                    if valid[index] {
                        sample_terms += 1;
                        sum_cy += coverage[index] * source[index][channel] * sample_weights[index];
                    }
                }
            }
            (
                ((used * sum_cy - sum_c * source_sums[channel]) / determinant).clamp(0.0, 1.0),
                ((sum_cc * source_sums[channel] - sum_c * sum_cy) / determinant).clamp(0.0, 1.0),
            )
        } else {
            let mean = source_sums[channel] / used.max(f32::EPSILON);
            (mean, mean)
        };
        foreground[channel] = fg;
        background[channel] = bg;
    }
    let mut error = 0.0;
    'samples: for index in 0..count {
        if valid[index] {
            for channel in 0..3 {
                sample_terms += 1;
                let predicted = foreground[channel] * coverage[index]
                    + background[channel] * (1.0 - coverage[index]);
                error += (source[index][channel] - predicted).powi(2) * sample_weights[index];
            }
            // Every remaining term is nonnegative, so this exact partial
            // score cannot recover enough to beat the previous winner.
            if glyph_fit == GlyphFit::Optimized && error >= best_error {
                break 'samples;
            }
        }
    }
    LinearColorFit {
        foreground,
        background,
        error,
        sample_terms,
    }
}

fn bayer_quantize(value: u8, x: usize, y: usize) -> u8 {
    const MATRIX: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    if f32::from(value) / 255.0 > (f32::from(MATRIX[y % 4][x % 4]) + 0.5) / 16.0 {
        255
    } else {
        0
    }
}

fn blue_noise_quantize(value: u8, x: usize, y: usize) -> u8 {
    // Fixed 8x8 rank tile generated offline by toroidal best-candidate
    // placement; using absolute subcell coordinates keeps it screen-anchored.
    const RANKS: [[u8; 8]; 8] = [
        [24, 32, 16, 40, 31, 55, 22, 38],
        [51, 9, 54, 2, 60, 13, 43, 1],
        [20, 46, 23, 33, 25, 35, 26, 53],
        [41, 6, 39, 10, 37, 4, 42, 15],
        [19, 34, 28, 57, 17, 61, 30, 63],
        [48, 12, 59, 0, 58, 11, 45, 3],
        [21, 62, 27, 52, 29, 49, 18, 44],
        [50, 5, 36, 14, 56, 7, 47, 8],
    ];
    let threshold = (f32::from(RANKS[y % 8][x % 8]) + 0.5) / 64.0;
    if f32::from(value) / 255.0 > threshold {
        255
    } else {
        0
    }
}

fn dither_quantize(value: u8, x: usize, y: usize, dither: Dither) -> u8 {
    match dither {
        Dither::None => value,
        Dither::Bayer => bayer_quantize(value, x, y),
        Dither::BlueNoise => blue_noise_quantize(value, x, y),
    }
}

fn srgb_to_linear(value: u8) -> f32 {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        std::array::from_fn(|value| {
            let value = value as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        })
    })[usize::from(value)]
}

fn linear_to_srgb(value: f32) -> u8 {
    const LUT_SIZE: usize = 65_536;
    static LUT: OnceLock<Box<[u8]>> = OnceLock::new();
    let lut = LUT.get_or_init(|| {
        (0..LUT_SIZE)
            .map(|index| {
                let linear = index as f32 / (LUT_SIZE - 1) as f32;
                let encoded = if linear <= 0.0031308 {
                    linear * 12.92
                } else {
                    1.055 * linear.powf(1.0 / 2.4) - 0.055
                };
                (encoded * 255.0).round() as u8
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    lut[(value.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32).round() as usize]
}

fn otsu_threshold(histogram: &[usize; 256], count: usize) -> u8 {
    if count == 0 {
        return 128;
    }
    let total_sum = histogram
        .iter()
        .enumerate()
        .map(|(value, amount)| value as f64 * *amount as f64)
        .sum::<f64>();
    let mut background_count = 0usize;
    let mut background_sum = 0.0f64;
    let mut best_score = 0.0f64;
    let mut best_threshold = 128u8;
    for (threshold, amount) in histogram.iter().copied().enumerate().take(255) {
        background_count += amount;
        background_sum += threshold as f64 * amount as f64;
        let foreground_count = count.saturating_sub(background_count);
        if background_count == 0 || foreground_count == 0 {
            continue;
        }
        let background_mean = background_sum / background_count as f64;
        let foreground_mean = (total_sum - background_sum) / foreground_count as f64;
        let difference = background_mean - foreground_mean;
        let score = background_count as f64 * foreground_count as f64 * difference * difference;
        if score > best_score {
            best_score = score;
            best_threshold = (threshold + 1) as u8;
        }
    }
    best_threshold
}

#[cfg(test)]
mod tests {
    use super::{
        fit_subcell_cell, mark_exact_reuse_tiles, paint_pixel, srgb_to_linear, ExposureNormalizer,
        FontRasterizer,
    };
    use crate::render::{
        ColorFit, ColorReconstruction, ColorStyle, ContrastMode, Dither, GlyphFit, GlyphSearch,
        Quality, RasterPaint, ToneCell,
    };

    fn perceptual_cell_fit(
        raster: &FontRasterizer,
        samples: &[[u8; 3]; 8],
        reconstruction: ColorReconstruction,
        readability: f32,
    ) -> (u8, [f32; 3], [f32; 3], f32) {
        let pixels = samples.iter().flatten().copied().collect::<Vec<_>>();
        let charset = b" .:-=+*#%@";
        let fit = fit_subcell_cell(
            &pixels,
            2,
            3,
            false,
            charset,
            &raster.glyphs,
            ColorFit::TwoColor,
            ColorStyle::Natural,
            true,
            GlyphSearch::Exhaustive,
            GlyphFit::Optimized,
            reconstruction,
            readability,
            0,
            1,
            2,
            4,
            &[0; 256],
            Dither::None,
        );
        let (foreground, background) = fit.2.expect("two-color match returns a fitted pair");
        let mask = raster.glyphs[fit.0 as usize]
            .as_ref()
            .expect("selected character has a cached raster mask");
        (
            fit.0,
            foreground.map(srgb_to_linear),
            background.map(srgb_to_linear),
            mask.mean_coverage,
        )
    }

    #[test]
    fn exact_reuse_tiles_skip_unchanged_cells_and_recheck_changed_cells() {
        let (cell_width, cell_height, factor_x, factor_y, channels) = (6, 5, 2, 4, 3);
        let sample_width = cell_width * factor_x;
        let mut cached = vec![37u8; sample_width * cell_height * factor_y * channels];
        let mut current = cached.clone();
        let changed_cell = cell_width + 4;
        let changed_offset = (factor_y * sample_width + 4 * factor_x) * channels + 1;
        current[changed_offset] = 38;
        let mut flags = vec![false; cell_width * cell_height];

        mark_exact_reuse_tiles(
            &current,
            &cached,
            sample_width,
            channels,
            cell_width,
            cell_height,
            factor_x,
            factor_y,
            &mut flags,
        );

        assert!(!flags[changed_cell]);
        assert_eq!(
            flags.iter().filter(|&&reused| reused).count(),
            flags.len() - 1
        );
        cached[changed_offset] = current[changed_offset];
        mark_exact_reuse_tiles(
            &current,
            &cached,
            sample_width,
            channels,
            cell_width,
            cell_height,
            factor_x,
            factor_y,
            &mut flags,
        );
        assert!(flags.iter().all(|&reused| reused));
    }

    fn mean_color_error(
        samples: &[[u8; 3]; 8],
        foreground: [f32; 3],
        background: [f32; 3],
        coverage: f32,
    ) -> (f32, f32) {
        let target = std::array::from_fn::<_, 3, _>(|channel| {
            samples
                .iter()
                .map(|pixel| srgb_to_linear(pixel[channel]))
                .sum::<f32>()
                / samples.len() as f32
        });
        let reconstructed = std::array::from_fn::<_, 3, _>(|channel| {
            foreground[channel] * coverage + background[channel] * (1.0 - coverage)
        });
        let color_error = (0..3)
            .map(|channel| (target[channel] - reconstructed[channel]).powi(2))
            .sum::<f32>();
        let luma = |rgb: [f32; 3]| 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        (color_error, (luma(target) - luma(reconstructed)).abs())
    }

    #[test]
    fn incremental_painter_erases_changed_regions_and_invalidates_transferred_buffers() {
        let tones = || {
            (0..6)
                .map(|index| ToneCell {
                    glyph: b"@#. +%"[index],
                    foreground: [40 + index as u8 * 17, 100, 210],
                    background: (index == 1).then_some([12, 30, 50]),
                    braille: index == 4,
                })
                .collect::<Vec<_>>()
        };
        let create = || {
            FontRasterizer::new(
                3,
                2,
                b"@#.+%",
                25,
                19,
                Quality::Balanced,
                (2, 1, 20, 16),
                ColorFit::TwoColor,
            )
            .unwrap()
        };
        let mut reference = create();
        let mut optimized = create();
        reference.set_raster_paint(RasterPaint::Reference);
        optimized.set_raster_paint(RasterPaint::Optimized);
        let first = tones();
        reference.paint_tones(&first).unwrap();
        optimized.paint_tones(&first).unwrap();

        let mut next = first.clone();
        next[0].foreground = [240, 20, 15];
        next[1].background = Some([70, 5, 90]);
        next[2] = ToneCell {
            glyph: b' ',
            foreground: [0; 3],
            background: None,
            braille: false,
        };
        next[4].glyph = 0xff;
        reference.paint_tones(&next).unwrap();
        optimized.paint_tones(&next).unwrap();
        assert_eq!(optimized.rgb, reference.rgb);
        assert_eq!(optimized.last_raster_cells_painted(), 4);
        assert!(optimized.last_raster_cleared_bytes() < reference.last_raster_cleared_bytes());
        assert_eq!(&optimized.rgb[..3], &[0, 0, 0]);
        assert_eq!(&optimized.rgb[optimized.rgb.len() - 3..], &[0, 0, 0]);

        let old_buffer = optimized.take_rgb_buffer();
        let replacement = vec![127; old_buffer.len()];
        drop(old_buffer);
        optimized.restore_rgb_buffer(replacement);
        let changed = next.iter().copied().rev().collect::<Vec<_>>();
        reference.paint_tones(&changed).unwrap();
        optimized.paint_tones(&changed).unwrap();
        assert_eq!(
            optimized.rgb, reference.rgb,
            "transferred RGB buffers require a full repaint"
        );
        assert_eq!(
            optimized.last_raster_cleared_bytes(),
            optimized.rgb.len() as u64
        );
    }

    #[test]
    fn perceptual_fit_reduces_actual_ink_mean_error_and_readability_preserves_mean() {
        let charset = b" .:-=+*#%@";
        let raster = FontRasterizer::new(
            1,
            1,
            charset,
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        let samples = [
            [
                [255, 252, 240],
                [255, 252, 240],
                [222, 214, 200],
                [222, 214, 200],
                [178, 169, 155],
                [178, 169, 155],
                [140, 134, 126],
                [140, 134, 126],
            ],
            [
                [229, 164, 125],
                [220, 151, 110],
                [204, 132, 94],
                [226, 158, 118],
                [190, 118, 83],
                [215, 144, 103],
                [177, 105, 76],
                [207, 135, 98],
            ],
            [
                [15, 22, 34],
                [20, 28, 40],
                [28, 35, 44],
                [36, 40, 48],
                [12, 18, 30],
                [24, 31, 42],
                [43, 45, 50],
                [18, 24, 35],
            ],
            [
                [246, 40, 20],
                [210, 28, 18],
                [170, 24, 22],
                [248, 72, 32],
                [126, 16, 24],
                [222, 34, 20],
                [186, 30, 26],
                [236, 56, 28],
            ],
        ];
        let mut total_legacy_error = 0.0;
        let mut total_perceptual_error = 0.0;
        let mut total_legacy_luma_error = 0.0;
        let mut total_perceptual_luma_error = 0.0;
        let mut readability_changed = false;
        for case in samples {
            let (_, legacy_fg, legacy_bg, legacy_coverage) =
                perceptual_cell_fit(&raster, &case, ColorReconstruction::Legacy, 0.0);
            let (glyph, perceptual_fg, perceptual_bg, perceptual_coverage) =
                perceptual_cell_fit(&raster, &case, ColorReconstruction::Perceptual, 0.0);
            assert_eq!(legacy_coverage, perceptual_coverage);
            let (legacy_error, legacy_luma_error) =
                mean_color_error(&case, legacy_fg, legacy_bg, legacy_coverage);
            let (perceptual_error, perceptual_luma_error) =
                mean_color_error(&case, perceptual_fg, perceptual_bg, perceptual_coverage);
            total_legacy_error += legacy_error;
            total_perceptual_error += perceptual_error;
            total_legacy_luma_error += legacy_luma_error;
            total_perceptual_luma_error += perceptual_luma_error;

            let (_, readable_fg, readable_bg, readable_coverage) =
                perceptual_cell_fit(&raster, &case, ColorReconstruction::Perceptual, 1.0);
            let (readable_error, readable_luma_error) =
                mean_color_error(&case, readable_fg, readable_bg, readable_coverage);
            assert!(
                readable_error <= perceptual_error + 0.001,
                "readable RGB error {readable_error} exceeded perceptual error {perceptual_error}"
            );
            assert!(
                readable_luma_error <= perceptual_luma_error + 0.001,
                "readable luma error {readable_luma_error} exceeded perceptual error {perceptual_luma_error}"
            );
            let contrast = |foreground: [f32; 3], background: [f32; 3]| {
                (0..3)
                    .map(|channel| (foreground[channel] - background[channel]).abs())
                    .fold(0.0, f32::max)
            };
            readability_changed |=
                contrast(readable_fg, readable_bg) > contrast(perceptual_fg, perceptual_bg) + 0.01;
            assert!(raster.glyphs[glyph as usize].is_some());
        }
        assert!(
            total_perceptual_error < total_legacy_error,
            "actual native-ink mean RGB error did not improve: legacy={total_legacy_error}, perceptual={total_perceptual_error}"
        );
        assert!(
            total_perceptual_luma_error < total_legacy_luma_error,
            "actual native-ink mean luma error did not improve: legacy={total_legacy_luma_error}, perceptual={total_perceptual_luma_error}"
        );
        assert!(
            readability_changed,
            "readability did not increase glyph contrast"
        );
    }

    #[test]
    fn optimized_color_fit_matches_reference_on_balanced_detail_and_adversarial_samples() {
        use super::{fit_subcell_cell, FontRasterizer};
        use crate::render::{ColorFit, ColorStyle, Dither, GlyphFit, GlyphSearch, Quality};

        let charset = (b' '..=b'~').collect::<Vec<_>>();
        let mut state = 0x9e37_79b9u32;
        for quality in [Quality::Balanced, Quality::Detail] {
            let (factor_x, factor_y) = quality.sample_factor();
            let count = factor_x * factor_y;
            let raster = FontRasterizer::new(
                1,
                1,
                &charset,
                8,
                16,
                quality,
                (0, 0, 8, 16),
                ColorFit::TwoColor,
            )
            .unwrap();
            for case in 0..40 {
                let mut samples = vec![0u8; count * 3];
                for (index, pixel) in samples.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    for (channel, value) in pixel.iter_mut().enumerate() {
                        if case == 0 {
                            *value = [48, 96, 180][channel];
                        } else if case == 1 {
                            *value = if (index + channel) % 2 == 0 { 0 } else { 255 };
                        } else {
                            state ^= state << 13;
                            state ^= state >> 17;
                            state ^= state << 5;
                            *value = (state >> 24) as u8;
                        }
                    }
                }
                let args = (
                    &samples[..],
                    factor_x,
                    3,
                    false,
                    &charset[..],
                    &raster.glyphs[..],
                    ColorFit::TwoColor,
                    ColorStyle::Natural,
                    true,
                    GlyphSearch::Exhaustive,
                    ColorReconstruction::Legacy,
                    0.5,
                    0,
                    1,
                    factor_x,
                    factor_y,
                    &[0; 256],
                    Dither::None,
                );
                let reference = fit_subcell_cell(
                    args.0,
                    args.1,
                    args.2,
                    args.3,
                    args.4,
                    args.5,
                    args.6,
                    args.7,
                    args.8,
                    args.9,
                    GlyphFit::Reference,
                    args.10,
                    args.11,
                    args.12,
                    args.13,
                    args.14,
                    args.15,
                    args.16,
                    args.17,
                );
                let optimized = fit_subcell_cell(
                    args.0,
                    args.1,
                    args.2,
                    args.3,
                    args.4,
                    args.5,
                    args.6,
                    args.7,
                    args.8,
                    args.9,
                    GlyphFit::Optimized,
                    args.10,
                    args.11,
                    args.12,
                    args.13,
                    args.14,
                    args.15,
                    args.16,
                    args.17,
                );
                assert_eq!(optimized.0, reference.0, "quality={quality:?} case={case}");
                assert_eq!(optimized.1, reference.1, "quality={quality:?} case={case}");
                assert_eq!(optimized.2, reference.2, "quality={quality:?} case={case}");
                assert_eq!(optimized.5, reference.5, "quality={quality:?} case={case}");
                assert_eq!(optimized.3, reference.3);
                assert!(optimized.4 <= reference.4);
            }

            let row_width = factor_x * 3;
            let mut row_samples = vec![0u8; row_width * factor_y * 3];
            for value in &mut row_samples {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *value = (state >> 24) as u8;
            }
            let mut reference_row = FontRasterizer::new(
                3,
                1,
                &charset,
                24,
                16,
                quality,
                (0, 0, 24, 16),
                ColorFit::TwoColor,
            )
            .unwrap();
            let mut optimized_row = FontRasterizer::new(
                3,
                1,
                &charset,
                24,
                16,
                quality,
                (0, 0, 24, 16),
                ColorFit::TwoColor,
            )
            .unwrap();
            reference_row.set_glyph_fit(GlyphFit::Reference);
            optimized_row.set_glyph_fit(GlyphFit::Optimized);
            let reference_cells = reference_row
                .match_subcells(
                    &row_samples,
                    row_width as u16,
                    factor_y as u16,
                    false,
                    &charset,
                    false,
                    false,
                    ContrastMode::Stable,
                    Dither::None,
                )
                .unwrap()
                .0
                .to_vec();
            let optimized_cells = optimized_row
                .match_subcells(
                    &row_samples,
                    row_width as u16,
                    factor_y as u16,
                    false,
                    &charset,
                    false,
                    false,
                    ContrastMode::Stable,
                    Dither::None,
                )
                .unwrap()
                .0
                .to_vec();
            assert_eq!(
                optimized_cells, reference_cells,
                "row glyphs for {quality:?}"
            );
            assert_eq!(optimized_row.averaged_pixels, reference_row.averaged_pixels);
            assert_eq!(optimized_row.matched_colors, reference_row.matched_colors);
            assert_eq!(
                optimized_row.last_candidate_evaluations,
                reference_row.last_candidate_evaluations
            );
            assert!(optimized_row.last_fit_sample_terms < reference_row.last_fit_sample_terms);
        }
    }

    #[test]
    fn natural_and_vivid_subcell_averages_keep_distinct_color_and_alpha_rules() {
        let samples = [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            [255, 255, 255, 255],
        ];
        let rgba = samples.into_iter().flatten().collect::<Vec<_>>();
        let mut natural = FontRasterizer::new(
            1,
            1,
            b".#",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let (_, natural_color) = natural
            .match_subcells(
                &rgba,
                2,
                4,
                true,
                b".#",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(natural_color, [127, 127, 127, 255]);

        let mut vivid = FontRasterizer::new(
            1,
            1,
            b".#",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        vivid.set_color_style(ColorStyle::Vivid);
        let (_, vivid_color) = vivid
            .match_subcells(
                &rgba,
                2,
                4,
                true,
                b".#",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(vivid_color, [188, 188, 188, 255]);

        let transparent = [[255, 0, 0, 255], [0, 0, 255, 0]]
            .into_iter()
            .cycle()
            .take(8)
            .flatten()
            .collect::<Vec<_>>();
        let (_, natural_alpha) = natural
            .match_subcells(
                &transparent,
                2,
                4,
                true,
                b".#",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(natural_alpha, [255, 0, 0, 255]);
        let (_, vivid_alpha) = vivid
            .match_subcells(
                &transparent,
                2,
                4,
                true,
                b".#",
                false,
                false,
                ContrastMode::Stable,
                Dither::None,
            )
            .unwrap();
        assert_eq!(vivid_alpha, [255, 0, 0, 128]);
    }

    #[test]
    fn natural_braille_keeps_byte_average_while_vivid_uses_linear_light() {
        let samples = [[0, 0, 0], [255, 255, 255]]
            .into_iter()
            .cycle()
            .take(8)
            .flatten()
            .collect::<Vec<_>>();
        let mut natural = FontRasterizer::new(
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
        let natural_tone = natural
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
        assert_eq!(natural_tone.foreground, [127, 127, 127]);

        let mut vivid = FontRasterizer::new(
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
        vivid.set_color_style(ColorStyle::Vivid);
        let vivid_tone = vivid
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
        assert!(vivid_tone.foreground[0] > natural_tone.foreground[0]);
    }

    #[test]
    fn parallel_cell_row_painting_matches_ordered_reference_exactly() {
        let tones: Vec<_> = (0..24 * 16)
            .map(|index| ToneCell {
                glyph: b"@#. "[index % 4],
                foreground: [
                    (index as u8).wrapping_mul(13),
                    (index as u8).wrapping_mul(7),
                    255 - index as u8,
                ],
                background: (index % 3 == 0).then_some([17, 41, 93]),
                braille: index % 11 == 0,
            })
            .collect();
        let mut parallel = FontRasterizer::new(
            24,
            16,
            b"@#.",
            2600,
            1100,
            Quality::Detail,
            (2, 3, 2595, 1093),
            ColorFit::TwoColor,
        )
        .unwrap();
        let mut ordered = FontRasterizer::new(
            24,
            16,
            b"@#.",
            2600,
            1100,
            Quality::Detail,
            (2, 3, 2595, 1093),
            ColorFit::TwoColor,
        )
        .unwrap();
        parallel.set_raster_paint(RasterPaint::Optimized);
        ordered.set_raster_paint(RasterPaint::Reference);
        parallel.paint_tones_mode(&tones, true).unwrap();
        ordered.paint_tones_mode(&tones, false).unwrap();
        assert_eq!(parallel.rgb, ordered.rgb);
        let mut changed = tones.clone();
        changed[0].foreground = [255, 0, 0];
        changed[17].background = Some([3, 5, 7]);
        parallel.paint_tones_mode(&changed, true).unwrap();
        ordered.paint_tones_mode(&changed, false).unwrap();
        assert_eq!(parallel.rgb, ordered.rgb);
        assert_eq!(parallel.last_raster_cells_painted(), 2);
        assert!(parallel.last_raster_cleared_bytes() < ordered.last_raster_cleared_bytes());

        // Content narrower and shorter than its grid produces overlapping
        // rectangles under the existing minimum-one-pixel rule; it must use
        // the deterministic ordered painter.
        let mut unusual_parallel = FontRasterizer::new(
            8,
            8,
            b"@#.",
            18,
            12,
            Quality::Detail,
            (1, 1, 5, 5),
            ColorFit::Foreground,
        )
        .unwrap();
        let mut unusual_ordered = FontRasterizer::new(
            8,
            8,
            b"@#.",
            18,
            12,
            Quality::Detail,
            (1, 1, 5, 5),
            ColorFit::Foreground,
        )
        .unwrap();
        let unusual_tones = &tones[..64];
        unusual_parallel
            .paint_tones_mode(unusual_tones, true)
            .unwrap();
        unusual_ordered
            .paint_tones_mode(unusual_tones, false)
            .unwrap();
        assert_eq!(unusual_parallel.rgb, unusual_ordered.rgb);
    }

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
    fn balanced_foreground_keeps_flat_tones_and_custom_ramp_choices() {
        let mut balanced = FontRasterizer::new(
            1,
            1,
            b" .:-=+*#%@",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let flat = [72u8; 24];
        let (cells, _) = balanced
            .match_subcells(
                &flat,
                2,
                4,
                false,
                b" .:-=+*#%@",
                false,
                false,
                ContrastMode::None,
                Dither::None,
            )
            .unwrap();
        assert_eq!(cells, &[b" .:-=+*#%@"[72 * 9 / 255]]);

        let mut custom = FontRasterizer::new(
            1,
            1,
            b"ABCD",
            8,
            16,
            Quality::Balanced,
            (0, 0, 8, 16),
            ColorFit::Foreground,
        )
        .unwrap();
        let mut edge = Vec::new();
        for _ in 0..4 {
            edge.extend_from_slice(&[16, 16, 16, 200, 200, 200]);
        }
        let (cells, _) = custom
            .match_subcells(
                &edge,
                2,
                4,
                false,
                b"ABCD",
                false,
                false,
                ContrastMode::None,
                Dither::None,
            )
            .unwrap();
        let average = ((16u32 * 4 + 200 * 4) / 8) as usize;
        assert_eq!(cells, &[b"ABCD"[average * 3 / 255]]);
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
    fn temporal_hold_keeps_the_glyph_but_refits_local_equal_luma_color_changes() {
        use crate::render::weighted_luma;

        let red = [255, 0, 0];
        let blue = [0, 80, 255];
        assert_eq!(weighted_luma(&red), weighted_luma(&blue));

        let mut raster = FontRasterizer::new(
            6,
            1,
            b".#@",
            48,
            16,
            Quality::Balanced,
            (0, 0, 48, 16),
            ColorFit::TwoColor,
        )
        .unwrap();
        raster.set_temporal_stability(true);

        let frame = |changed: [u8; 3]| {
            let mut samples = Vec::with_capacity(12 * 4 * 3);
            for _ in 0..4 {
                for cell in 0..6 {
                    let color = if cell == 0 { changed } else { [72; 3] };
                    samples.extend_from_slice(&color);
                    samples.extend_from_slice(&color);
                }
            }
            samples
        };
        let first = frame(red);
        let next = frame(blue);
        let render_tones = |raster: &mut FontRasterizer, samples: &[u8]| {
            let (cells, colors) = raster
                .match_subcells(
                    samples,
                    12,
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
            raster
                .prepare_matched_tones(&cells, &colors, false, false)
                .unwrap()
                .to_vec()
        };

        let mut first_tones = render_tones(&mut raster, &first);
        raster.apply_temporal_stability_with_gray(&first, 12, 4, false, false, &mut first_tones);
        let mut next_tones = render_tones(&mut raster, &next);
        raster.apply_temporal_stability_with_gray(&next, 12, 4, false, false, &mut next_tones);

        assert_eq!(next_tones[0].glyph, first_tones[0].glyph);
        assert_eq!(next_tones[0].foreground, blue);
        assert_eq!(next_tones[0].background, Some(blue));
        assert_eq!(next_tones[1].foreground, first_tones[1].foreground);
    }

    #[test]
    fn temporal_scene_cut_resets_on_full_frame_chroma_change_at_constant_luma() {
        use crate::render::weighted_luma;

        let red = [255, 0, 0];
        let blue = [0, 80, 255];
        assert_eq!(weighted_luma(&red), weighted_luma(&blue));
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
        raster.set_temporal_stability(true);

        let render_and_stabilize = |raster: &mut FontRasterizer, color: [u8; 3]| {
            let samples = color.repeat(8);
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
            let mut tones = raster
                .prepare_matched_tones(&cells, &colors, false, false)
                .unwrap()
                .to_vec();
            raster.apply_temporal_stability_with_gray(&samples, 2, 4, false, false, &mut tones);
            samples
        };

        render_and_stabilize(&mut raster, red);
        let blue_samples = render_and_stabilize(&mut raster, blue);
        assert_eq!(raster.temporal_samples, blue_samples);
        assert_eq!(raster.temporal_tones[0].foreground, blue);
        assert_eq!(raster.temporal_tones[0].background, Some(blue));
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
