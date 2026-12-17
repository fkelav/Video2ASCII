#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Source,
    ShortEdge(u32),
    Explicit(u32, u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorManagement {
    #[default]
    Legacy,
    Accurate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceMatrix {
    #[default]
    Auto,
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceRange {
    #[default]
    Auto,
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceTransfer {
    #[default]
    Auto,
    Bt709,
    Srgb,
    Bt2020_10,
    Bt2020_12,
    Smpte2084,
    Hlg,
    Linear,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SourcePrimaries {
    #[default]
    Auto,
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy)]
pub struct ExportOptions<'a> {
    pub width: Option<u16>,
    pub resolution: Option<Resolution>,
    pub crop: Option<crate::geometry::CropRect>,
    pub dither: crate::render::Dither,
    pub gif_palette: GifPalette,
    pub glyph_mode: crate::render::GlyphMode,
    pub braille_threshold: crate::render::BrailleThreshold,
    pub contrast: crate::render::ContrastMode,
    pub color_fit: crate::render::ColorFit,
    pub color_style: crate::render::ColorStyle,
    pub glyph_search: crate::render::GlyphSearch,
    pub glyph_fit: crate::render::GlyphFit,
    pub color_reconstruction: crate::render::ColorReconstruction,
    pub ascii_readability: f32,
    pub raster_paint: crate::render::RasterPaint,
    pub reuse_static: bool,
    pub temporal_stability: bool,
    pub scaler: Scaler,
    pub encoder_preset: EncoderPreset,
    pub encoder_quality: Option<u8>,
    pub encoder: Encoder,
    pub chroma: Chroma,
    pub hwaccel: HwAccel,
    pub exposure: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub export_cell_aspect: f64,
    pub quality: crate::render::Quality,
    pub fps: f64,
    pub pipeline: ExportPipeline,
    pub charset: &'a [u8],
    pub invert: bool,
    pub gray: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Scaler {
    #[default]
    Lanczos,
    Bicubic,
    Area,
    Bilinear,
}

impl Scaler {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Lanczos => "lanczos",
            Self::Bicubic => "bicubic",
            Self::Area => "area",
            Self::Bilinear => "bilinear",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum EncoderPreset {
    Fast,
    #[default]
    Balanced,
    High,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportPipeline {
    #[default]
    Auto,
    Serial,
    Async,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Encoder {
    #[default]
    Auto,
    #[value(name = "auto-hw")]
    AutoHardware,
    Cpu,
    Nvenc,
    Qsv,
    Vaapi,
    Amf,
    #[value(name = "videotoolbox")]
    VideoToolbox,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Chroma {
    #[default]
    #[value(name = "420")]
    Yuv420,
    #[value(name = "444")]
    Yuv444,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum HwAccel {
    #[default]
    Off,
    Auto,
    Cuda,
    Qsv,
    Vaapi,
    #[value(name = "videotoolbox")]
    VideoToolbox,
}

impl HwAccel {
    pub fn ffmpeg_name(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::Cuda => Some("cuda"),
            Self::Qsv => Some("qsv"),
            Self::Vaapi => Some("vaapi"),
            Self::VideoToolbox => Some("videotoolbox"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum RenderPreset {
    Fast,
    #[default]
    Balanced,
    High,
    Ultra,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportProfile {
    Fast,
    Faithful,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum GifPalette {
    #[default]
    Streaming,
    Fixed,
}
