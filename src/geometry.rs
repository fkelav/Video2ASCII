use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, bail, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CropRect {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

impl CropRect {
    pub fn filter(self) -> String {
        format!("crop={}:{}:{}:{}", self.width, self.height, self.x, self.y)
    }
    pub fn display_aspect(self, source_aspect: f64, raw_oriented_size: (u32, u32)) -> f64 {
        (f64::from(self.width) / f64::from(self.height))
            * (source_aspect / (f64::from(raw_oriented_size.0) / f64::from(raw_oriented_size.1)))
    }
}

/// Sample a bounded set of timestamp windows. Seeking separately keeps the
/// amount of decoded material independent of clip length.
pub fn detect_consensus_crop_bounded(
    input: &Path,
    duration_seconds: Option<f64>,
) -> Result<Option<CropRect>> {
    const SAMPLE_COUNT: usize = 9;
    const MAX_WINDOW_SECONDS: f64 = 1.0;
    let duration = duration_seconds.filter(|duration| duration.is_finite() && *duration > 0.0);
    let (timestamps, window) = if let Some(duration) = duration {
        let last = (duration - 0.001).max(0.0);
        let timestamps = (0..SAMPLE_COUNT)
            .map(|index| last * index as f64 / (SAMPLE_COUNT - 1) as f64)
            .collect::<Vec<_>>();
        let window = (duration / SAMPLE_COUNT as f64)
            .max(0.1)
            .min(MAX_WINDOW_SECONDS);
        (timestamps, window)
    } else {
        (vec![0.0], MAX_WINDOW_SECONDS)
    };
    let mut logs = String::new();
    let mut successful_samples = 0usize;
    for timestamp in timestamps {
        let timestamp = format!("{timestamp:.3}");
        let window = format!("{window:.3}");
        let output = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "info", "-ss", &timestamp, "-i"])
            .arg(input)
            .args([
                "-t",
                &window,
                "-vf",
                "fps=4,cropdetect=limit=24:round=2:reset=1:skip=0",
                "-an",
                "-sn",
                "-dn",
                "-f",
                "null",
                "-",
            ])
            .output()
            .map_err(|error| anyhow!(error).context("could not start FFmpeg crop detection"))?;
        if output.status.success() {
            successful_samples += 1;
            logs.push_str(&String::from_utf8_lossy(&output.stderr));
            logs.push('\n');
        }
    }
    if successful_samples == 0 {
        bail!("FFmpeg crop detection could not read any sampled timestamp windows");
    }
    Ok(consensus_crop(&logs))
}

fn consensus_crop(log: &str) -> Option<CropRect> {
    let mut counts = HashMap::<CropRect, usize>::new();
    for token in log
        .split_whitespace()
        .filter_map(|line| line.strip_prefix("crop="))
    {
        let fields = token
            .split(':')
            .filter_map(|part| part.parse::<u32>().ok())
            .collect::<Vec<_>>();
        if let [width, height, x, y] = fields.as_slice() {
            *counts
                .entry(CropRect {
                    width: *width,
                    height: *height,
                    x: *x,
                    y: *y,
                })
                .or_default() += 1;
        }
    }
    let votes = counts
        .into_iter()
        .flat_map(|(crop, count)| std::iter::repeat_n(crop, count))
        .collect::<Vec<_>>();
    if votes.is_empty() {
        return None;
    }
    let mut best: Option<(usize, u64, CropRect)> = None;
    for anchor in &votes {
        let mut cluster = HashMap::<CropRect, usize>::new();
        for vote in votes
            .iter()
            .filter(|vote| {
                vote.width.abs_diff(anchor.width) <= 2
                    && vote.height.abs_diff(anchor.height) <= 2
                    && vote.x.abs_diff(anchor.x) <= 2
                    && vote.y.abs_diff(anchor.y) <= 2
            })
            .copied()
        {
            *cluster.entry(vote).or_default() += 1;
        }
        let cluster_len = cluster.values().sum::<usize>();
        let (conservative, _) = cluster
            .iter()
            .max_by_key(|(crop, count)| (**count, crop.width as u64 * crop.height as u64))?;
        let conservative = *conservative;
        let area = conservative.width as u64 * conservative.height as u64;
        if best.is_none_or(|(best_count, best_area, _)| {
            cluster_len > best_count || (cluster_len == best_count && area > best_area)
        }) {
            best = Some((cluster_len, area, conservative));
        }
    }
    let (count, _, crop) = best?;
    (count * 100 >= votes.len() * 68).then_some(crop)
}

/// Resolved relationship between source display geometry, terminal cells, and
/// the physical RGB canvas written by raster exports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub columns: u16,
    pub rows: u16,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub display_aspect: f64,
    pub content_x: u32,
    pub content_y: u32,
    pub content_width: u32,
    pub content_height: u32,
}

impl Geometry {
    pub fn from_source(display_aspect: f64, columns: u16, canvas: (u32, u32)) -> Result<Self> {
        if !display_aspect.is_finite() || display_aspect <= 0.0 || columns == 0 {
            bail!("invalid source display geometry");
        }
        let canvas_aspect = f64::from(canvas.0) / f64::from(canvas.1);
        let (content_width, content_height) = if canvas_aspect > display_aspect {
            (
                (f64::from(canvas.1) * display_aspect).round() as u32,
                canvas.1,
            )
        } else {
            (
                canvas.0,
                (f64::from(canvas.0) / display_aspect).round() as u32,
            )
        };
        let content_width = content_width.max(2) / 2 * 2;
        let content_height = content_height.max(2) / 2 * 2;
        Self {
            columns,
            rows: 1,
            canvas_width: canvas.0,
            canvas_height: canvas.1,
            display_aspect,
            content_x: (canvas.0 - content_width) / 2,
            content_y: (canvas.1 - content_height) / 2,
            content_width,
            content_height,
        }
        .with_columns(columns)
    }

    pub fn with_columns(self, columns: u16) -> Result<Self> {
        self.with_columns_and_cell_aspect(columns, 0.5)
    }

    pub fn with_columns_and_cell_aspect(mut self, columns: u16, cell_aspect: f64) -> Result<Self> {
        if columns == 0 {
            bail!("invalid source display geometry");
        }
        if !cell_aspect.is_finite() || !(0.1..=4.0).contains(&cell_aspect) {
            bail!("export cell aspect must be between 0.1 and 4");
        }
        self.columns = columns;
        self.rows = (f64::from(columns) * cell_aspect / self.display_aspect)
            .round()
            .clamp(1.0, f64::from(u16::MAX)) as u16;
        let cells = usize::from(columns) * usize::from(self.rows);
        if cells > 4_000_000 {
            bail!("output is too large ({columns}x{} cells)", self.rows);
        }
        Ok(self)
    }

    pub fn source_canvas(width: u32, height: u32) -> (u32, u32) {
        (nearest_even(width.max(2)), nearest_even(height.max(2)))
    }

    pub fn short_edge_canvas(display_aspect: f64, short_edge: u32) -> Result<(u32, u32)> {
        if !display_aspect.is_finite() || display_aspect <= 0.0 || short_edge == 0 {
            bail!("invalid source display geometry");
        }
        let (width, height) = if display_aspect >= 1.0 {
            (
                (f64::from(short_edge) * display_aspect).round() as u32,
                short_edge,
            )
        } else {
            (
                short_edge,
                (f64::from(short_edge) / display_aspect).round() as u32,
            )
        };
        Self::explicit_canvas(width, height)
    }

    pub fn explicit_canvas(width: u32, height: u32) -> Result<(u32, u32)> {
        if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
            bail!("resolution dimensions must be between 1 and 16384 pixels");
        }
        Ok((nearest_even(width), nearest_even(height)))
    }
}

fn nearest_even(value: u32) -> u32 {
    let lower = value / 2 * 2;
    let upper = lower.saturating_add(2);
    if value - lower < upper - value {
        lower.max(2)
    } else {
        upper.max(2)
    }
}

#[cfg(test)]
mod tests {
    use super::{consensus_crop, CropRect, Geometry};

    #[test]
    fn source_canvas_retains_even_display_dimensions() {
        assert_eq!(Geometry::source_canvas(640, 360), (640, 360));
        assert_eq!(Geometry::source_canvas(641, 359), (642, 360));
    }

    #[test]
    fn explicit_dimensions_round_to_codec_safe_even_dimensions() {
        assert_eq!(Geometry::explicit_canvas(1280, 720).unwrap(), (1280, 720));
        assert_eq!(Geometry::explicit_canvas(1279, 719).unwrap(), (1280, 720));
        assert!(Geometry::explicit_canvas(0, 10).is_err());
    }

    #[test]
    fn short_edge_presets_preserve_landscape_and_portrait_aspect() {
        assert_eq!(
            Geometry::short_edge_canvas(16.0 / 9.0, 720).unwrap(),
            (1280, 720)
        );
        assert_eq!(
            Geometry::short_edge_canvas(16.0 / 9.0, 1024).unwrap(),
            (1820, 1024)
        );
        assert_eq!(
            Geometry::short_edge_canvas(16.0 / 9.0, 1080).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            Geometry::short_edge_canvas(16.0 / 9.0, 1440).unwrap(),
            (2560, 1440)
        );
        assert_eq!(
            Geometry::short_edge_canvas(9.0 / 16.0, 720).unwrap(),
            (720, 1280)
        );
        assert!(Geometry::short_edge_canvas(f64::NAN, 720).is_err());
    }

    #[test]
    fn fitted_content_width_supports_auto_raster_grid_with_padding() {
        let wide = Geometry::from_source(16.0 / 9.0, 1, (1920, 1080)).unwrap();
        assert_eq!(
            wide.with_columns((wide.content_width / 8) as u16)
                .unwrap()
                .columns,
            240
        );
        let ultra = Geometry::from_source(16.0 / 9.0, 1, (2560, 1440)).unwrap();
        assert_eq!(
            ultra
                .with_columns((ultra.content_width / 8) as u16)
                .unwrap()
                .columns,
            320
        );
        let tall = Geometry::from_source(9.0 / 16.0, 1, (1080, 1920)).unwrap();
        let auto = tall.with_columns((tall.content_width / 8) as u16).unwrap();
        assert_eq!(tall.content_width, 1080);
        assert_eq!(auto.columns, 135);
        let padded = Geometry::from_source(4.0 / 3.0, 1, (1920, 1080)).unwrap();
        assert_eq!(padded.content_width, 1440);
        assert_eq!(
            padded
                .with_columns((padded.content_width / 8) as u16)
                .unwrap()
                .columns,
            180
        );
    }

    #[test]
    fn geometry_pads_to_preserve_source_aspect() {
        let geometry = Geometry::from_source(16.0 / 9.0, 80, (720, 720)).unwrap();
        assert_eq!((geometry.content_x, geometry.content_y), (0, 158));
        assert_eq!(
            (geometry.content_width, geometry.content_height),
            (720, 404)
        );
        let square = Geometry::from_source(1.0, 80, (720, 720)).unwrap();
        assert_eq!(
            (
                square.content_x,
                square.content_y,
                square.content_width,
                square.content_height
            ),
            (0, 0, 720, 720)
        );
    }

    #[test]
    fn crop_consensus_uses_the_most_stable_sampled_rectangle() {
        let log =
            "crop=640:360:0:0 crop=640:360:0:0 crop=642:360:0:0 crop=640:340:0:10 crop=640:360:0:0";
        assert_eq!(
            consensus_crop(log),
            Some(CropRect {
                width: 640,
                height: 360,
                x: 0,
                y: 0
            })
        );
        assert_eq!(
            consensus_crop(
                "crop=640:360:0:0 crop=640:340:0:10 crop=600:360:20:0 crop=580:360:30:0"
            ),
            None
        );
    }

    #[test]
    fn portrait_fit_is_centered_in_landscape_canvas() {
        let geometry = Geometry::from_source(9.0 / 16.0, 80, (640, 360)).unwrap();
        assert!(geometry.content_x > 200);
        assert_eq!(geometry.content_y, 0);
        assert!(geometry.content_width < 250);
        assert_eq!(geometry.content_height, 360);
    }
}
