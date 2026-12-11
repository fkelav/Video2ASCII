mod benchmark;
mod decoder;
mod export_options;
mod geometry;
mod html;
mod media;
mod output_file;
mod playback;
mod probe;
mod progress;
mod raster;
mod render;

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;
use export_options::GifPalette;
use export_options::{ExportOptions, Resolution};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Convert video to ASCII art in the terminal or export HTML, GIF, or MP4"
)]
struct Args {
    /// Input video file
    input: PathBuf,

    /// Export HTML, GIF, or MP4; the path extension selects the format and existing files are preserved
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Maximum output columns (raster exports default to about 8 pixels per cell; HTML/benchmarks use 80, playback fits the terminal)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    width: Option<u16>,

    /// MP4/GIF canvas: source, 720p, 1024p, 1080p, 1440p, or explicit WIDTHxHEIGHT (default: MP4 1080p minimum, GIF source)
    #[arg(long, value_parser = parse_resolution)]
    resolution: Option<Resolution>,

    /// Glyph cell display aspect ratio for terminal playback (default: 0.5)
    #[arg(long, value_parser = parse_cell_aspect)]
    cell_aspect: Option<f64>,

    /// Rendering quality mode
    #[arg(long, value_enum, default_value = "balanced")]
    quality: render::Quality,

    /// Detect a stable clip-wide crop from black bars
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(["auto"]))]
    crop_bars: Option<String>,

    /// Ordered subcell dither mode
    #[arg(long, value_enum, default_value = "none")]
    dither: render::Dither,

    /// GIF palette strategy; streaming avoids clip-sized frame spools
    #[arg(long, value_enum, default_value = "streaming")]
    gif_palette: GifPalette,

    /// Cell glyph rendering mode
    #[arg(long, value_enum, default_value = "ascii")]
    glyph_mode: render::GlyphMode,

    /// Tone normalization for raster rendering
    #[arg(long, value_enum)]
    contrast: Option<render::ContrastChoice>,

    /// Fit cell foreground only, or foreground and background colors
    #[arg(long, value_enum, default_value = "foreground")]
    color_fit: render::ColorFit,

    /// Frame rate for playback and exports (defaults to the source rate; benchmarks process every source frame)
    #[arg(long, value_parser = parse_fps)]
    fps: Option<f64>,

    /// Render source colors with ANSI true color (the default)
    #[arg(long, group = "color_mode")]
    color: bool,

    /// Render grayscale instead of source colors
    #[arg(long, group = "color_mode")]
    gray: bool,

    /// Density preset (classic, simple, binary, full) or literal printable ASCII ramp from dark to light [alias: --preset]
    #[arg(long, visible_alias = "preset")]
    charset: Option<String>,

    /// Reverse brightness mapping
    #[arg(long)]
    invert: bool,

    /// Disable contrast normalization; foreground mode otherwise uses legacy per-frame stretching
    #[arg(long)]
    no_contrast_stretch: bool,

    /// Decode and render every source frame without terminal output or playback delays; cannot use --fps or --output
    #[arg(long)]
    benchmark: bool,
}

fn parse_resolution(value: &str) -> Result<Resolution, anyhow::Error> {
    if value == "source" {
        return Ok(Resolution::Source);
    }
    match value {
        "720p" => return Ok(Resolution::ShortEdge(720)),
        "1024p" => return Ok(Resolution::ShortEdge(1024)),
        "1080p" => return Ok(Resolution::ShortEdge(1080)),
        "1440p" => return Ok(Resolution::ShortEdge(1440)),
        _ => {}
    }
    let Some((w, h)) = value.split_once('x').or_else(|| value.split_once('X')) else {
        bail!("resolution must be source, 720p, 1024p, 1080p, 1440p, or WIDTHxHEIGHT");
    };
    Ok(Resolution::Explicit(
        w.parse().context("invalid resolution width")?,
        h.parse().context("invalid resolution height")?,
    ))
}

fn default_charset(color_fit: render::ColorFit, quality: render::Quality) -> &'static str {
    if color_fit == render::ColorFit::TwoColor
        && matches!(quality, render::Quality::Balanced | render::Quality::Detail)
    {
        "full"
    } else {
        "classic"
    }
}

fn parse_cell_aspect(value: &str) -> Result<f64, anyhow::Error> {
    let aspect: f64 = value.parse().context("invalid cell aspect ratio")?;
    if aspect.is_finite() && (0.1..=4.0).contains(&aspect) {
        Ok(aspect)
    } else {
        bail!("cell aspect ratio must be between 0.1 and 4")
    }
}

fn parse_fps(value: &str) -> Result<f64, anyhow::Error> {
    let fps: f64 = value
        .parse()
        .with_context(|| format!("invalid FPS value {value:?}"))?;
    if fps.is_finite() && (0.1..=240.0).contains(&fps) {
        Ok(fps)
    } else {
        bail!("FPS must be between 0.1 and 240")
    }
}

fn main() {
    if let Err(error) = run(Args::parse()) {
        eprintln!("vid2ascii: {error:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let metadata = std::fs::metadata(&args.input)
        .with_context(|| format!("cannot read input {}", args.input.display()))?;
    if !metadata.is_file() {
        bail!("input is not a regular file: {}", args.input.display());
    }

    let info = probe::probe(&args.input)?;
    let charset = render::resolve_charset(
        args.charset
            .as_deref()
            .unwrap_or(default_charset(args.color_fit, args.quality)),
    )?;
    let contrast_stretch = !args.no_contrast_stretch;
    let contrast_mode = if !contrast_stretch {
        render::ContrastMode::None
    } else {
        match args.contrast {
            Some(render::ContrastChoice::Stable) => render::ContrastMode::Stable,
            Some(render::ContrastChoice::Adaptive) => render::ContrastMode::Adaptive,
            Some(render::ContrastChoice::None) => render::ContrastMode::None,
            None if args.color_fit == render::ColorFit::Foreground => render::ContrastMode::Legacy,
            None => render::ContrastMode::Stable,
        }
    };
    let crop = if args.crop_bars.is_some() {
        geometry::detect_consensus_crop(&args.input)?
    } else {
        None
    };

    if let Some(output) = args.output.as_deref() {
        if args.benchmark {
            bail!("--benchmark cannot be combined with --output");
        }
        let extension = output
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let fps = args.fps.unwrap_or(info.nominal_fps);
        if matches!(extension.to_ascii_lowercase().as_str(), "html" | "htm")
            && args.resolution.is_some()
        {
            bail!("--resolution is currently supported for MP4 and GIF exports");
        }
        let export_options = ExportOptions {
            width: args.width,
            resolution: match args.resolution {
                Some(Resolution::Explicit(w, h)) => {
                    let (width, height) = geometry::Geometry::explicit_canvas(w, h)?;
                    Some(Resolution::Explicit(width, height))
                }
                other => other,
            },
            quality: args.quality,
            crop,
            dither: args.dither,
            gif_palette: args.gif_palette,
            glyph_mode: args.glyph_mode,
            contrast: contrast_mode,
            color_fit: args.color_fit,
            fps,
            charset: &charset,
            invert: args.invert,
            gray: args.gray,
        };
        if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") {
            html::export(&args.input, output, &info, export_options)?;
        } else if extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("mp4") {
            media::export(&args.input, output, &info, export_options)?;
        } else {
            bail!("output extension must be .html, .htm, .gif, or .mp4");
        }
        return Ok(());
    }

    if args.benchmark {
        if args.fps.is_some() {
            bail!("--fps is for timed playback; --benchmark processes every source frame");
        }
        benchmark::run(
            &args.input,
            &info,
            args.width.unwrap_or(80),
            &charset,
            args.invert,
            contrast_stretch,
            crop,
        )
    } else {
        playback::play(
            &args.input,
            &info,
            playback::PlaybackOptions {
                requested_width: args.width,
                fps: args.fps.unwrap_or(info.nominal_fps),
                charset: &charset,
                invert: args.invert,
                color: args.color || !args.gray,
                gray: args.gray,
                cell_aspect: args.cell_aspect.unwrap_or(0.5),
                crop,
                quality: args.quality,
                glyph_mode: args.glyph_mode,
                dither: args.dither,
                contrast: contrast_mode,
                color_fit: args.color_fit,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{default_charset, parse_resolution, Resolution};

    #[test]
    fn full_charset_is_default_only_for_balanced_and_detail_two_color_modes() {
        use crate::render::{ColorFit, Quality};
        assert_eq!(
            default_charset(ColorFit::Foreground, Quality::Balanced),
            "classic"
        );
        assert_eq!(
            default_charset(ColorFit::TwoColor, Quality::Classic),
            "classic"
        );
        assert_eq!(
            default_charset(ColorFit::TwoColor, Quality::Balanced),
            "full"
        );
        assert_eq!(default_charset(ColorFit::TwoColor, Quality::Detail), "full");
    }

    #[test]
    fn resolution_parser_accepts_presets_source_and_explicit_dimensions() {
        assert_eq!(parse_resolution("source").unwrap(), Resolution::Source);
        assert_eq!(
            parse_resolution("720p").unwrap(),
            Resolution::ShortEdge(720)
        );
        assert_eq!(
            parse_resolution("1024p").unwrap(),
            Resolution::ShortEdge(1024)
        );
        assert_eq!(
            parse_resolution("1080p").unwrap(),
            Resolution::ShortEdge(1080)
        );
        assert_eq!(
            parse_resolution("1440p").unwrap(),
            Resolution::ShortEdge(1440)
        );
        assert_eq!(
            parse_resolution("1280x720").unwrap(),
            Resolution::Explicit(1280, 720)
        );
    }
}
