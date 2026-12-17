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
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::Parser;
use export_options::GifPalette;
use export_options::{
    Chroma, ColorManagement, Encoder, EncoderPreset, ExportOptions, ExportPipeline, ExportProfile,
    HwAccel, RenderPreset, Resolution, Scaler, SourceMatrix, SourcePrimaries, SourceRange,
    SourceTransfer,
};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Convert video to ASCII art in the terminal or export HTML, GIF, MP4, or MKV",
    long_about = "Convert video to ASCII art in the terminal or export HTML, GIF, MP4, or MKV.\n\nUSAGE EXAMPLES:\n  vid2ascii clip.mp4\n  vid2ascii clip.mp4 --output clip.html\n  vid2ascii clip.mp4 --output rendered.mp4 --export-profile fast\n  vid2ascii build   Build a locked release binary from this source checkout (exact bare form only)\n\nIf your input file is literally named build, use ./build or -- build."
)]
struct Args {
    /// Input video file
    input: PathBuf,

    /// Export HTML, GIF, MP4, or MKV; the path extension selects the format and existing files are preserved
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Maximum output columns (raster exports default to about 8 pixels per cell; HTML/benchmarks use 80, playback fits the terminal)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    width: Option<u16>,

    /// MP4/GIF/MKV canvas: source, 720p, 1024p, 1080p, 1440p, 2160p, or explicit WIDTHxHEIGHT (default: MP4/MKV 1080p minimum, GIF source)
    #[arg(long, value_parser = parse_resolution)]
    resolution: Option<Resolution>,

    /// Coordinated export defaults: fast or faithful (explicit options take precedence)
    #[arg(long, value_enum)]
    export_profile: Option<ExportProfile>,

    /// Glyph cell display aspect ratio for terminal playback (default: 0.5)
    #[arg(long, value_parser = parse_cell_aspect)]
    cell_aspect: Option<f64>,

    /// Glyph cell aspect ratio for raster and HTML exports (default: 0.5)
    #[arg(long, value_parser = parse_cell_aspect)]
    export_cell_aspect: Option<f64>,

    /// Rendering quality mode
    #[arg(long, value_enum)]
    quality: Option<render::Quality>,

    /// Rendering preset; explicit --quality and --color-fit override its defaults
    #[arg(long, value_enum)]
    render_preset: Option<RenderPreset>,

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

    /// Braille dot threshold; adaptive uses a frame-wide Otsu split
    #[arg(long, value_enum, default_value = "fixed")]
    braille_threshold: render::BrailleThreshold,

    /// Tone normalization for raster rendering
    #[arg(long, value_enum)]
    contrast: Option<render::ContrastChoice>,

    /// Fit cell foreground only, or foreground and background colors
    #[arg(long, value_enum)]
    color_fit: Option<render::ColorFit>,

    /// Two-color reconstruction model
    #[arg(long, value_enum)]
    color_reconstruction: Option<render::ColorReconstruction>,

    /// Balance glyph readability against photographic color similarity (0 to 1)
    #[arg(long, value_parser = parse_readability)]
    ascii_readability: Option<f32>,

    /// Foreground color profile; vivid brightens strokes using measured glyph ink coverage
    #[arg(long, value_enum, default_value = "natural")]
    color_style: render::ColorStyle,

    /// Glyph fitting search strategy
    #[arg(long, value_enum, default_value = "exhaustive")]
    glyph_search: render::GlyphSearch,

    /// Two-color sample fitting implementation
    #[arg(long, value_enum, default_value = "optimized")]
    glyph_fit: render::GlyphFit,

    /// Raster painter implementation
    #[arg(long, value_enum, default_value = "optimized")]
    raster_paint: render::RasterPaint,

    /// Reuse exact unchanged cell samples from the previous frame
    #[arg(long)]
    reuse_static: bool,

    /// Reduce small frame-to-frame glyph changes; resets on scene cuts
    #[arg(long)]
    temporal_stability: bool,

    /// FFmpeg scaler used for source sampling and output geometry
    #[arg(long, value_enum, default_value = "lanczos")]
    scaler: Scaler,

    /// MP4 encoder speed/compression preset (independent of renderer quality)
    #[arg(long, value_enum)]
    encoder_preset: Option<EncoderPreset>,

    /// Encoder quality index from 0 (highest) to 51 (smallest; CRF/CQ/QP mapping depends on backend)
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=51))]
    encoder_quality: Option<u8>,

    /// MP4 encoder backend (auto uses the legacy CPU order; auto-hw probes hardware then falls back)
    #[arg(long, value_enum)]
    encoder: Option<Encoder>,

    /// Raster-to-encoder pipeline; auto selects a memory-bounded asynchronous writer when beneficial
    #[arg(long, value_enum, default_value = "auto")]
    export_pipeline: ExportPipeline,

    /// MP4 chroma subsampling (444 requires libx264 or NVENC)
    #[arg(long, value_enum)]
    chroma: Option<Chroma>,

    /// Opt-in FFmpeg hardware decode backend (off uses software decoding)
    #[arg(long, value_enum, default_value = "off")]
    hwaccel: HwAccel,

    /// Color conversion pipeline used for raster rendering and MP4 export
    #[arg(long, value_enum)]
    color_management: Option<ColorManagement>,

    /// Override the input YUV/RGB matrix assumption
    #[arg(long, value_enum, default_value = "auto")]
    source_matrix: SourceMatrix,

    /// Override the input range assumption
    #[arg(long, value_enum, default_value = "auto")]
    source_range: SourceRange,

    /// Override the input transfer function
    #[arg(long, value_enum, default_value = "auto")]
    source_transfer: SourceTransfer,

    /// Override the input color primaries
    #[arg(long, value_enum, default_value = "auto")]
    source_primaries: SourcePrimaries,

    /// Exposure adjustment in EV (-4 to +4)
    #[arg(long, default_value = "0", value_parser = parse_exposure)]
    exposure: f32,

    /// Color saturation multiplier (0 to 2; 1 preserves source saturation)
    #[arg(long, default_value = "1", value_parser = parse_saturation)]
    saturation: f32,

    /// Linear-light gamma adjustment (0.25 to 4; 1 preserves source tones)
    #[arg(long, default_value = "1", value_parser = parse_gamma)]
    gamma: f32,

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

    /// Include terminal ANSI serialization time and byte counts in --benchmark
    #[arg(long, requires = "benchmark")]
    benchmark_ansi: bool,

    /// Include real raster painting time and metrics in --benchmark
    #[arg(long, requires = "benchmark")]
    benchmark_export: bool,

    /// Write an MP4 using the normal export pipeline and report its timing in --benchmark
    #[arg(long, value_name = "PATH", requires = "benchmark")]
    benchmark_mp4: Option<PathBuf>,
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
        "2160p" => return Ok(Resolution::ShortEdge(2160)),
        _ => {}
    }
    let Some((w, h)) = value.split_once('x').or_else(|| value.split_once('X')) else {
        bail!("resolution must be source, 720p, 1024p, 1080p, 1440p, 2160p, or WIDTHxHEIGHT");
    };
    Ok(Resolution::Explicit(
        w.parse().context("invalid resolution width")?,
        h.parse().context("invalid resolution height")?,
    ))
}

fn ffmpeg_has_zscale() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-filters"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.split_whitespace().any(|field| field == "zscale"))
        })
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

fn parse_exposure(value: &str) -> Result<f32, anyhow::Error> {
    let exposure: f32 = value.parse().context("invalid exposure EV")?;
    if exposure.is_finite() && (-4.0..=4.0).contains(&exposure) {
        Ok(exposure)
    } else {
        bail!("exposure must be between -4 and +4 EV")
    }
}

fn parse_saturation(value: &str) -> Result<f32, anyhow::Error> {
    let saturation: f32 = value.parse().context("invalid saturation multiplier")?;
    if saturation.is_finite() && (0.0..=2.0).contains(&saturation) {
        Ok(saturation)
    } else {
        bail!("saturation must be between 0 and 2")
    }
}

fn parse_gamma(value: &str) -> Result<f32, anyhow::Error> {
    let gamma: f32 = value.parse().context("invalid gamma value")?;
    if gamma.is_finite() && (0.25..=4.0).contains(&gamma) {
        Ok(gamma)
    } else {
        bail!("gamma must be between 0.25 and 4")
    }
}

fn parse_readability(value: &str) -> Result<f32, anyhow::Error> {
    let readability: f32 = value.parse().context("invalid ASCII readability")?;
    if readability.is_finite() && (0.0..=1.0).contains(&readability) {
        Ok(readability)
    } else {
        bail!("ASCII readability must be between 0 and 1")
    }
}

fn main() {
    let cli_args: Vec<_> = std::env::args_os().skip(1).collect();
    if is_build_invocation(&cli_args) {
        if let Err(error) = build_from_checkout() {
            eprintln!("vid2ascii: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = run(Args::parse()) {
        eprintln!("vid2ascii: {error:#}");
        std::process::exit(1);
    }
}

fn is_build_invocation(args: &[std::ffi::OsString]) -> bool {
    args.len() == 1 && args[0] == std::ffi::OsStr::new("build")
}

fn build_from_checkout() -> Result<()> {
    let cwd = std::env::current_dir().context("cannot determine current directory")?;
    let manifest = cwd.join("Cargo.toml");
    let source = cwd.join("src").join("main.rs");
    let is_expected_checkout = manifest.is_file()
        && source.is_file()
        && std::fs::read_to_string(&manifest)
            .map(|text| {
                text.lines()
                    .any(|line| line.trim() == "name = \"vid2ascii\"")
            })
            .unwrap_or(false);
    if !is_expected_checkout {
        bail!("`vid2ascii build` must be run from the vid2ascii source checkout (the directory containing Cargo.toml and src/main.rs). To convert a file named build, use `vid2ascii ./build` or `vid2ascii -- build`.");
    }
    let status = Command::new("cargo")
        .args(["build", "--locked", "--release"])
        .current_dir(&cwd)
        .status()
        .context("Cargo was not found or could not start; install Rust/Cargo and run `cargo build --locked --release` from the vid2ascii checkout")?;
    if !status.success() {
        bail!("release build failed; run `cargo build --locked --release` from the vid2ascii checkout for the full diagnostic");
    }
    let executable = if cfg!(windows) {
        "vid2ascii.exe"
    } else {
        "vid2ascii"
    };
    println!(
        "Release build succeeded. Default executable path: target/release/{executable}. If Cargo uses a custom target directory, look under its release/ subdirectory."
    );
    Ok(())
}

fn run(args: Args) -> Result<()> {
    let profile_render_preset = match args.export_profile {
        Some(ExportProfile::Fast) => RenderPreset::Fast,
        Some(ExportProfile::Faithful) => RenderPreset::High,
        None => RenderPreset::Balanced,
    };
    let (preset_quality, preset_color_fit) =
        match args.render_preset.unwrap_or(profile_render_preset) {
            RenderPreset::Fast => (render::Quality::Classic, render::ColorFit::Foreground),
            RenderPreset::Balanced => (render::Quality::Balanced, render::ColorFit::Foreground),
            RenderPreset::High => (render::Quality::Balanced, render::ColorFit::TwoColor),
            RenderPreset::Ultra => (render::Quality::Detail, render::ColorFit::TwoColor),
        };
    let quality = args.quality.unwrap_or(preset_quality);
    let color_fit = args.color_fit.unwrap_or(preset_color_fit);
    let (
        profile_encoder_preset,
        profile_encoder,
        profile_chroma,
        profile_color_management,
        profile_reconstruction,
        profile_readability,
    ) = match args.export_profile {
        Some(ExportProfile::Fast) => (
            EncoderPreset::Fast,
            Encoder::AutoHardware,
            Chroma::Yuv420,
            ColorManagement::Legacy,
            render::ColorReconstruction::Legacy,
            0.5,
        ),
        Some(ExportProfile::Faithful) => (
            EncoderPreset::High,
            Encoder::AutoHardware,
            Chroma::Yuv420,
            ColorManagement::Accurate,
            render::ColorReconstruction::Perceptual,
            0.0,
        ),
        None => (
            EncoderPreset::Balanced,
            Encoder::Auto,
            Chroma::Yuv420,
            ColorManagement::Legacy,
            render::ColorReconstruction::Legacy,
            0.5,
        ),
    };
    let encoder_preset = args.encoder_preset.unwrap_or(profile_encoder_preset);
    let encoder = args.encoder.unwrap_or(profile_encoder);
    let chroma = args.chroma.unwrap_or(profile_chroma);
    let color_reconstruction = args.color_reconstruction.unwrap_or(profile_reconstruction);
    let ascii_readability = args.ascii_readability.unwrap_or(profile_readability);
    let mut color_management = args.color_management.unwrap_or(profile_color_management);
    if args.export_profile == Some(ExportProfile::Faithful)
        && args.color_management.is_none()
        && !ffmpeg_has_zscale()
    {
        eprintln!(
            "FFmpeg zscale is unavailable; faithful profile is using legacy color conversion"
        );
        color_management = ColorManagement::Legacy;
    }
    let metadata = std::fs::metadata(&args.input)
        .with_context(|| format!("cannot read input {}", args.input.display()))?;
    if !metadata.is_file() {
        bail!("input is not a regular file: {}", args.input.display());
    }

    let mut info = probe::probe(&args.input)?;
    info.color_management = color_management;
    info.source_matrix = args.source_matrix;
    info.source_range = args.source_range;
    info.source_transfer = args.source_transfer;
    info.source_primaries = args.source_primaries;
    let charset = render::resolve_charset(
        args.charset
            .as_deref()
            .unwrap_or(default_charset(color_fit, quality)),
    )?;
    let contrast_stretch = !args.no_contrast_stretch;
    let contrast_mode = if !contrast_stretch {
        render::ContrastMode::None
    } else {
        match args.contrast {
            Some(render::ContrastChoice::Stable) => render::ContrastMode::Stable,
            Some(render::ContrastChoice::Adaptive) => render::ContrastMode::Adaptive,
            Some(render::ContrastChoice::None) => render::ContrastMode::None,
            None if color_fit == render::ColorFit::Foreground => render::ContrastMode::Legacy,
            None => render::ContrastMode::Stable,
        }
    };
    let crop = if args.crop_bars.is_some() {
        geometry::detect_consensus_crop_bounded(&args.input, info.duration_seconds)?
    } else {
        None
    };

    let benchmark_mp4 = args.benchmark_mp4.is_some();
    if benchmark_mp4 && args.output.is_some() {
        bail!("--benchmark-mp4 cannot be combined with --output");
    }
    let output_path = args.output.as_deref().or(args.benchmark_mp4.as_deref());
    if let Some(output) = output_path {
        if args.benchmark && !benchmark_mp4 {
            bail!("--benchmark cannot be combined with --output");
        }
        let extension = output
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        // Preserve one-frame inputs as one frame even when an output rate was
        // requested; duplicating that frame changes the clip's source content.
        let fps = if info.frame_count == Some(1) {
            info.nominal_fps
        } else {
            args.fps.unwrap_or(info.nominal_fps)
        };
        if matches!(extension.to_ascii_lowercase().as_str(), "html" | "htm")
            && args.resolution.is_some()
        {
            bail!("--resolution is currently supported for MP4, GIF, and MKV exports");
        }
        let export_options = ExportOptions {
            width: args.width,
            resolution: match args.resolution {
                Some(Resolution::Explicit(w, h)) => {
                    let (width, height) = geometry::Geometry::explicit_canvas(w, h)?;
                    Some(Resolution::Explicit(width, height))
                }
                Some(resolution) => Some(resolution),
                None if args.export_profile == Some(ExportProfile::Fast)
                    && extension.eq_ignore_ascii_case("mp4")
                    && info.display_width.min(info.display_height) < 1080 =>
                {
                    Some(Resolution::Source)
                }
                None => None,
            },
            quality,
            crop,
            dither: args.dither,
            gif_palette: args.gif_palette,
            glyph_mode: args.glyph_mode,
            braille_threshold: args.braille_threshold,
            contrast: contrast_mode,
            color_fit,
            color_style: args.color_style,
            glyph_search: args.glyph_search,
            glyph_fit: args.glyph_fit,
            color_reconstruction,
            ascii_readability,
            raster_paint: args.raster_paint,
            reuse_static: args.reuse_static,
            temporal_stability: args.temporal_stability,
            scaler: args.scaler,
            encoder_preset,
            encoder_quality: args.encoder_quality,
            encoder,
            chroma,
            hwaccel: args.hwaccel,
            exposure: args.exposure,
            saturation: args.saturation,
            fps,
            pipeline: args.export_pipeline,
            charset: &charset,
            invert: args.invert,
            gray: args.gray,
            gamma: args.gamma,
            export_cell_aspect: args.export_cell_aspect.unwrap_or(0.5),
        };
        if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") {
            html::export(&args.input, output, &info, export_options)?;
        } else if extension.eq_ignore_ascii_case("gif")
            || extension.eq_ignore_ascii_case("mp4")
            || extension.eq_ignore_ascii_case("mkv")
        {
            media::export(&args.input, output, &info, export_options)?;
        } else {
            bail!("output extension must be .html, .htm, .gif, .mp4, or .mkv");
        }
        return Ok(());
    }

    if args.benchmark {
        if args.fps.is_some() && !benchmark_mp4 {
            bail!("--fps is for timed playback; --benchmark processes every source frame");
        }
        benchmark::run(
            &args.input,
            &info,
            args.width.unwrap_or(80),
            &charset,
            args.invert,
            quality,
            args.glyph_mode,
            args.braille_threshold,
            args.dither,
            contrast_mode,
            args.gray,
            args.color || !args.gray,
            color_fit,
            args.color_style,
            args.benchmark_ansi,
            args.benchmark_export,
            args.glyph_search,
            args.glyph_fit,
            color_reconstruction,
            ascii_readability,
            args.raster_paint,
            args.reuse_static,
            args.temporal_stability,
            args.scaler,
            args.exposure,
            args.saturation,
            args.gamma,
            args.hwaccel,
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
                quality,
                glyph_mode: args.glyph_mode,
                braille_threshold: args.braille_threshold,
                dither: args.dither,
                contrast: contrast_mode,
                color_fit,
                color_reconstruction,
                ascii_readability,
                color_style: args.color_style,
                glyph_search: args.glyph_search,
                glyph_fit: args.glyph_fit,
                raster_paint: args.raster_paint,
                reuse_static: args.reuse_static,
                temporal_stability: args.temporal_stability,
                scaler: args.scaler,
                hwaccel: args.hwaccel,
                exposure: args.exposure,
                saturation: args.saturation,
                gamma: args.gamma,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{default_charset, is_build_invocation, parse_resolution, Resolution};
    use std::ffi::OsString;

    #[test]
    fn build_dispatch_accepts_only_the_exact_bare_command() {
        assert!(is_build_invocation(&[OsString::from("build")]));
        for args in [
            vec!["build", "--help"],
            vec!["build", "--width", "80"],
            vec!["build", "--output", "out.html"],
            vec!["build", "--"],
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(!is_build_invocation(&args));
        }
    }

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
